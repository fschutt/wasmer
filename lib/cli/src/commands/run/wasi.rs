use std::{
    collections::{BTreeSet, HashMap},
    ffi::OsString,
    path::{Path, PathBuf},
    str::FromStr,
    sync::{Arc, mpsc::Sender},
    time::Duration,
};

use anyhow::{Context, Result, bail};
use bytes::Bytes;
use clap::Parser;
use indexmap::IndexMap;
use itertools::Itertools;
use tokio::runtime::Handle;
use url::Url;
use virtual_fs::{
    ArcFileSystem, DeviceFile, FileSystem, MountFileSystem, OverlayFileSystem,
    RootFileSystemBuilder,
};
use virtual_net::{host::LocalNetworking, ruleset::Ruleset, via};
use wasmer::{Engine, Function, Instance, Memory32, Memory64, Module, RuntimeError, Store, Value};
use wasmer_config::package::PackageSource as PackageSpecifier;
use wasmer_types::ModuleHash;
#[cfg(feature = "journal")]
use wasmer_wasix::journal::{LogFileJournal, SnapshotTrigger};
use wasmer_wasix::{
    PluggableRuntime, RewindState, Runtime, WasiEnv, WasiEnvBuilder, WasiError, WasiFunctionEnv,
    WasiVersion,
    allowed_imports::{AllowedImports, ImportListError},
    bin_factory::BinaryPackage,
    capabilities::Capabilities,
    get_wasi_versions,
    http::HttpClient,
    journal::{CompactingLogFileJournal, DynJournal, DynReadableJournal},
    os::{TtyBridge, tty_sys::SysTty},
    rewind_ext,
    runners::{MAPPED_CURRENT_DIR_DEFAULT_PATH, NET_VIA_AUTH_VAR},
    runners::{MappedCommand, MappedDirectory, MountedDirectory},
    runtime::{
        module_cache::{FileSystemCache, ModuleCache},
        package_loader::{BuiltinPackageLoader, PackageLoader},
        resolver::{
            BackendSource, FileSystemSource, InMemorySource, LocalRegistrySource, MultiSource,
            Source, WebSource,
        },
        task_manager::{
            VirtualTaskManagerExt,
            tokio::{RuntimeOrHandle, TokioTaskManager},
        },
    },
    types::__WASI_STDIN_FILENO,
    wasmer_wasix_types::wasi::Errno,
};

use crate::{
    config::{UserRegistry, WasmerEnv},
    utils::{
        WAPM_SOURCE_CACHE_TIMEOUT, parse_envvar, parse_mapdir, parse_volume,
        registry_query_cache_dir,
    },
};

#[cfg(any(target_os = "linux", target_os = "macos"))]
use super::handed_folder::HandedFolder;
#[cfg(target_os = "linux")]
use super::last_filter::LastFilter;
use super::{CliPackageSource, ExecutableTarget};
#[cfg(any(target_os = "linux", target_os = "macos"))]
use wasmer_wasix::runtime::module_cache::HandedCache;

/// A directory of `--volume-ro` as a mount that only reads.
fn read_only_mount(MappedDirectory { host, guest }: &MappedDirectory) -> Result<MountedDirectory> {
    let resolved_host = host.canonicalize().with_context(|| {
        format!(
            "could not canonicalize path for argument '--volume-ro {}:{}'",
            host.display(),
            guest,
        )
    })?;
    Ok(MappedDirectory {
        host: resolved_host,
        guest: guest.clone(),
    }
    .into_read_only_mount())
}

/// Ends the guest when the folder of its job is gone: a server would wait for ever for a job that was killed.
#[cfg(unix)]
fn ends_with(folder: PathBuf) -> Result<()> {
    let watch = move || {
        while folder.is_dir() {
            std::thread::sleep(Duration::from_secs(2));
        }
        eprintln!("--net-loopback: the folder of the job is gone, so the guest ends");
        std::process::exit(1);
    };
    std::thread::Builder::new()
        .name("job-loopback".to_string())
        .spawn(watch)
        .context("--net-loopback")?;
    Ok(())
}

/// The network of `--net-line`. When the line ends the guest ends too: whoever started it is gone.
#[cfg(unix)]
fn network_line(line: &std::os::fd::OwnedFd) -> Result<virtual_net::line::LineNetworking> {
    line.try_clone()
        .and_then(|line| {
            virtual_net::line::LineNetworking::new(line, |end| {
                eprintln!("--net-line: {end}, so the guest ends");
                std::process::exit(1);
            })
        })
        .context("--net-line: one end of a pair of joined sockets")
}

/// Several times the length of a list with every function that the engine has.
#[cfg(unix)]
const LONGEST_IMPORT_LIST: usize = 256 * 1024;

/// Reads the list of `--imports` from the handle with this number.
#[cfg(unix)]
fn import_list(number: &str) -> Result<AllowedImports, String> {
    let list = super::handed::read_handed(number, LONGEST_IMPORT_LIST)?;
    let list = String::from_utf8(list).map_err(|why| format!("the list is no text ({why})"))?;
    list.parse().map_err(|why: ImportListError| why.to_string())
}

/// What `--net` opens for the guest. Without the option the guest has no network.
#[derive(Debug, Clone)]
pub enum Net {
    /// `--net=host`: every connection that this process can make.
    Host,
    /// `--net=ipv4:allow=127.0.0.1:80/in`: what a rule allows and none denies.
    Rules(Ruleset),
}

impl FromStr for Net {
    type Err = String;

    fn from_str(text: &str) -> std::result::Result<Net, String> {
        match text.trim() {
            "" => Err("say what the guest may reach: --net=RULES, for example --net=dns:allow=example.com:443, or \
                       --net=host for the whole network of this machine"
                .to_string()),
            "host" => Ok(Net::Host),
            rules => Ruleset::from_str(rules)
                .map(Net::Rules)
                .map_err(|why| why.to_string()),
        }
    }
}

/// The network of `--net-via`.
fn network_via(door: std::net::SocketAddr, job: Option<&Path>) -> Result<via::ViaNetworking> {
    let auth = match std::env::var(NET_VIA_AUTH_VAR) {
        Err(std::env::VarError::NotPresent) => None,
        // the text itself is in no message
        value => Some(
            value
                .ok()
                .and_then(|value| via::Auth::new(&value))
                .with_context(|| {
                    format!("{NET_VIA_AUTH_VAR} is not one line of printable ASCII characters")
                })?,
        ),
    };
    let network = via::ViaNetworking::new(door, auth).with_context(|| {
        format!("--net-via={door}: an address of this machine (127.0.0.1:PORT)")
    })?;
    let Some(folder) = job else {
        return Ok(network);
    };
    #[cfg(unix)]
    ends_with(folder.to_path_buf())?;
    #[cfg(unix)]
    return Ok(
        network.with_job(virtual_net::job::JobLoopback::new(folder).context("--net-loopback")?)
    );
    #[cfg(not(unix))]
    bail!(
        "--net-loopback={}: this system has no Unix sockets",
        folder.display()
    );
}

#[derive(Debug, Parser, Clone, Default)]
/// WASI Options
pub struct Wasi {
    /// Map a host directory to a different location for the Wasm module
    #[clap(
        long = "volume",
        name = "[HOST_DIR:]GUEST_DIR",
        value_parser = parse_volume,
    )]
    pub(crate) volumes: Vec<MappedDirectory>,

    /// Map a host directory to a location for the Wasm module that the module can read but not change
    #[clap(
        long = "volume-ro",
        name = "[HOST_DIR:]GUEST_DIR_RO",
        value_parser = parse_volume,
    )]
    pub(crate) read_only_volumes: Vec<MappedDirectory>,

    /// Give the guest a folder that the program which starts this one has opened.
    ///
    /// HANDLE is the number of the open folder and GUEST its absolute path in the guest. With `:ro` at the end the guest can
    /// read it but not change it. An example is `--folder=4:/app:ro`. The path of the folder on this machine is not asked for.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[clap(
        long = "folder",
        value_name = "HANDLE:GUEST[:ro]",
        require_equals = true,
        value_parser = HandedFolder::from_str
    )]
    pub(crate) folders: Vec<HandedFolder>,

    /// Take compiled code only from this folder, which the program that starts this one has opened, and only read there.
    ///
    /// HANDLE is the number of the open folder. It is the folder `compiled` in the cache of another run of this program, with
    /// the same options of the compiler. A module without code there is compiled at each start.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    #[clap(
        long = "compiled",
        value_name = "HANDLE",
        require_equals = true,
        conflicts_with = "disable_cache",
        value_parser = |number: &str| super::handed::handed(number).map(Arc::new)
    )]
    pub(crate) compiled: Option<Arc<std::os::fd::OwnedFd>>,

    // Legacy option
    #[clap(long = "dir", group = "wasi", hide = true)]
    pub(crate) pre_opened_directories: Vec<PathBuf>,

    // Legacy option
    #[clap(
        long = "mapdir",
        value_parser = parse_mapdir,
        hide = true
     )]
    pub(crate) mapped_dirs: Vec<MappedDirectory>,

    /// Set the module's initial CWD to this path; does not work with
    /// WASI preview 1 modules.
    #[clap(long = "cwd")]
    pub(crate) cwd: Option<PathBuf>,

    /// Pass custom environment variables
    #[clap(
        long = "env",
        name = "KEY=VALUE",
        value_parser=parse_envvar,
    )]
    pub(crate) env_vars: Vec<(String, String)>,

    /// Load environment variables from a dotenv file.
    #[clap(long = "env-file", name = "PATH")]
    pub(crate) env_file: Option<PathBuf>,

    /// Forward all host env variables to guest, except WASMER_HOST_PANIC_TAG
    #[clap(long, env)]
    pub(crate) forward_host_env: bool,

    /// The user id the guest runs as (getuid, and the owner its files show).
    /// Default 1000; 0 runs it as root.
    #[clap(long = "uid", name = "UID")]
    pub(crate) uid: Option<u32>,

    /// The group id the guest runs as. Default 1000.
    #[clap(long = "gid", name = "GID")]
    pub(crate) gid: Option<u32>,

    /// List of other containers this module depends on. `handle:6` is the open file of a package, as for the program itself
    #[clap(long = "use", name = "USE")]
    pub(crate) uses: Vec<String>,

    /// Webc packages that are explicitly included for execution, taking
    /// precedence over the registry ones: either a `*.webc` file, or a
    /// directory laid out `<namespace>/<name>/<version>.webc` and queried on
    /// demand like a registry. Resolves named dependencies from local files,
    /// offline.
    #[clap(long = "include-webc", name = "WEBC")]
    pub(super) include_webcs: Vec<PathBuf>,

    /// Resolve only from local sources (`--include-webc`, filesystem paths), never
    /// the registry. Needed offline, where a registry query would fail resolution.
    #[clap(long = "offline")]
    pub(super) offline: bool,

    /// List of injected atoms
    #[clap(long = "map-command", name = "MAPCMD")]
    pub(super) map_commands: Vec<String>,

    /// Give the guest a network: `--net=host` for the whole network of this machine, or `--net=RULES` for a part of it.
    ///
    /// Without this option and without --net-via the guest has none. With rules, a connection needs one that allows it and
    /// none that denies it.
    ///
    /// Rule Syntax:
    ///
    /// <rule-type>:<allow|deny>=<rule-expression>
    ///
    /// Examples:
    ///
    ///  - Allow a specific domain and port: dns:allow=example.com:80
    ///
    ///  - Deny a domain and all its subdomains on all ports: dns:deny=*danger.xyz:*
    ///
    ///  - Allow opening ipv4 sockets only on a specific IP and port: ipv4:allow=127.0.0.1:80/in.
    // `--net` alone is an empty text for `Net::from_str`, whose error names both forms
    #[clap(
        long = "net",
        value_name = "host|RULES",
        require_equals = true,
        num_args = 0..=1,
        default_missing_value = "",
        value_parser = Net::from_str
    )]
    pub networking: Option<Net>,

    /// Lead every TCP connection of the guest to one address of this machine, the door, and close everything else
    /// (UDP, ICMP, listening).
    ///
    /// The connection introduces itself with `CONNECT NAME:PORT HTTP/1.1`, and works when the door answers 200. No name is
    /// looked up here: the door gets the name that the guest asked for. When the variable WASMER_NET_VIA_AUTH is set, its
    /// text is sent as `Proxy-Authorization`; the guest never gets this variable.
    #[clap(
        long = "net-via",
        name = "IP:PORT",
        require_equals = true,
        conflicts_with = "networking"
    )]
    pub net_via: Option<std::net::SocketAddr>,

    /// The loopback of the guest, shared with every guest that gets the same folder: a port that one listens on is a Unix
    /// socket in it, and 127.0.0.1 and [::1] of the others lead there.
    ///
    /// The folder is there already, belongs to this user and is closed for every other one (mode 0700). Nothing of it is a
    /// port of the machine. When it is removed the guest ends.
    #[clap(
        long = "net-loopback",
        name = "FOLDER",
        require_equals = true,
        requires = "IP:PORT"
    )]
    pub net_loopback: Option<PathBuf>,

    /// Get every connection of the guest, out and in, from the program that starts this one.
    ///
    /// HANDLE is the number of an open handle: one end of a pair of joined stream sockets, whose other end that program
    /// keeps. It is asked for each connection and each port, and sends finished connections back. So this program opens no
    /// socket itself. When the other end is closed the guest ends.
    #[cfg(unix)]
    #[clap(
        long = "net-line",
        name = "HANDLE",
        require_equals = true,
        value_parser = |number: &str| super::handed::handed(number).map(Arc::new),
        conflicts_with_all = ["networking", "IP:PORT"]
    )]
    pub net_line: Option<Arc<std::os::fd::OwnedFd>>,

    /// The functions of the host that the guest may import. Without the option it may import every one.
    ///
    /// HANDLE is the number of an open handle of a text: one `module.name` for each line, for example
    /// `wasix_32v1.sock_open`. Every program, thread and library of the guest is compared with it before it starts, and one
    /// that wants more does not start.
    #[cfg(unix)]
    #[clap(
        long = "imports",
        value_name = "HANDLE",
        require_equals = true,
        value_parser = import_list
    )]
    pub imports: Option<AllowedImports>,

    /// One more filter of system calls, which this program sets for itself before it reads the module.
    ///
    /// HANDLE is the number of an open handle of the filter: seccomp instructions of 8 bytes each, in the byte order of this
    /// machine. It can only take calls away. The process has the flag "no new privileges" already.
    #[cfg(target_os = "linux")]
    #[clap(
        long = "last-filter",
        value_name = "HANDLE",
        require_equals = true,
        value_parser = LastFilter::from_handle
    )]
    pub last_filter: Option<LastFilter>,

    /// Disables the TTY bridge
    #[clap(long = "no-tty")]
    pub no_tty: bool,

    /// Experimental: shares the memory pages of parent and child
    /// copy-on-write at a fork (single-threaded processes, Linux and
    /// macOS) instead of copying the whole memory.
    #[clap(long = "cow-fork")]
    pub cow_fork: bool,

    /// Enables or disables asynchronous threading.
    ///
    /// If omitted, the runtime default is used.
    #[clap(
        long = "enable-async-threads",
        require_equals = true,
        default_missing_value = "true",
        num_args = 0..=1,
        action = clap::ArgAction::Set
    )]
    pub enable_async_threads: Option<bool>,

    /// Enables an exponential backoff (measured in milli-seconds) of
    /// the process CPU usage when there are no active run tokens (when set
    /// holds the maximum amount of time that it will pause the CPU)
    /// (default = off)
    #[clap(long = "enable-cpu-backoff")]
    pub enable_cpu_backoff: Option<u64>,

    /// Specifies one or more journal files that Wasmer will use to restore
    /// the state of the WASM process as it executes.
    ///
    /// The state of the WASM process and its sandbox will be reapplied using
    /// the journals in the order that you specify here.
    #[cfg(feature = "journal")]
    #[clap(long = "journal")]
    pub read_only_journals: Vec<PathBuf>,

    /// Specifies one or more journal files that Wasmer will use to restore
    /// and save the state of the WASM process as it executes.
    ///
    /// The state of the WASM process and its sandbox will be reapplied using
    /// the journals in the order that you specify here.
    ///
    /// The last journal file specified will be created if it does not exist
    /// and opened for read and write. New journal events will be written to this
    /// file
    #[cfg(feature = "journal")]
    #[clap(long = "journal-writable")]
    pub writable_journals: Vec<PathBuf>,

    /// Flag that indicates if the journal will be automatically compacted
    /// as it fills up and when the process exits
    #[cfg(feature = "journal")]
    #[clap(long = "enable-compaction")]
    pub enable_compaction: bool,

    /// Tells the compactor not to compact when the journal log file is closed
    #[cfg(feature = "journal")]
    #[clap(long = "without-compact-on-drop")]
    pub without_compact_on_drop: bool,

    /// Tells the compactor to compact when it grows by a certain factor of
    /// its original size. (i.e. '0.2' would be it compacts after the journal
    /// has grown by 20 percent)
    ///
    /// Default is to compact on growth that exceeds 15%
    #[cfg(feature = "journal")]
    #[clap(long = "with-compact-on-growth", default_value = "0.15")]
    pub with_compact_on_growth: f32,

    /// Indicates what events will cause a snapshot to be taken
    /// and written to the journal file.
    ///
    /// If not specified, the default is to snapshot when the process idles, when
    /// the process exits or periodically if an interval argument is also supplied,
    /// as well as when the process requests a snapshot explicitly.
    ///
    /// Additionally if the snapshot-on is not specified it will also take a snapshot
    /// on the first stdin, environ or socket listen - this can be used to accelerate
    /// the boot up time of WASM processes.
    #[cfg(feature = "journal")]
    #[clap(long = "snapshot-on")]
    pub snapshot_on: Vec<SnapshotTrigger>,

    /// Adds a periodic interval (measured in milli-seconds) that the runtime will automatically
    /// take snapshots of the running process and write them to the journal. When specifying
    /// this parameter it implies that `--snapshot-on interval` has also been specified.
    #[cfg(feature = "journal")]
    #[clap(long = "snapshot-period")]
    pub snapshot_interval: Option<u64>,

    /// If specified, the runtime will stop executing the WASM module after the first snapshot
    /// is taken.
    #[cfg(feature = "journal")]
    #[clap(long = "stop-after-snapshot")]
    pub stop_after_snapshot: bool,

    /// Skip writes to stdout and stderr when replying journal events to bootstrap a module.
    #[cfg(feature = "journal")]
    #[clap(long = "skip-journal-stdio")]
    pub skip_stdio_during_bootstrap: bool,

    /// Allow instances to send http requests.
    ///
    /// Access to domains is granted by default.
    #[clap(long)]
    pub http_client: bool,

    /// Require WASI modules to only import 1 version of WASI.
    #[clap(long = "deny-multiple-wasi-versions")]
    pub deny_multiple_wasi_versions: bool,

    /// Disable the cache for the compiled modules.
    ///
    /// Cache is used to speed up the loading of modules, as the
    /// generated artifacts are cached.
    #[clap(long = "disable-cache")]
    disable_cache: bool,
}

pub struct RunProperties {
    pub ctx: WasiFunctionEnv,
    pub path: PathBuf,
    pub invoke: Option<String>,
    pub args: Vec<String>,
}

/// Environment variables are arbitrary byte strings on unix, but `Wasi` stores
/// them as `String`, so reject the ones that cannot be represented.
fn utf8_env_part(part: OsString) -> Result<String> {
    part.into_string()
        .map_err(|part| anyhow::anyhow!("environment variable is not valid UTF-8: {part:?}"))
}

#[allow(dead_code)]
impl Wasi {
    pub fn map_dir(&mut self, alias: &str, target_on_disk: PathBuf) {
        self.volumes.push(MappedDirectory {
            guest: alias.to_string(),
            host: target_on_disk,
        });
    }

    pub fn set_env(&mut self, key: &str, value: &str) {
        self.env_vars.push((key.to_string(), value.to_string()));
    }

    pub(crate) fn resolved_env_vars(&self) -> Result<Vec<(String, String)>> {
        let mut env = IndexMap::new();
        if let Some(path) = &self.env_file {
            let entries = dotenvy::from_path_iter(path)
                .with_context(|| format!("Could not read env file '{}'", path.display()))?;
            for entry in entries {
                let (key, value) = entry
                    .with_context(|| format!("Could not parse env file '{}'", path.display()))?;
                env.insert(key, value);
            }
        }
        for (key, value) in &self.env_vars {
            env.insert(key.clone(), value.clone());
        }
        Ok(env.into_iter().collect())
    }

    /// Gets the WASI version (if any) for the provided module
    pub fn get_versions(module: &Module) -> Option<BTreeSet<WasiVersion>> {
        // Get the wasi version in non-strict mode, so multiple wasi versions
        // are potentially allowed.
        //
        // Checking for multiple wasi versions is handled outside this function.
        get_wasi_versions(module, false)
    }

    /// Checks if a given module has any WASI imports at all.
    pub fn has_wasi_imports(module: &Module) -> bool {
        // Get the wasi version in non-strict mode, so no other imports
        // are allowed
        get_wasi_versions(module, false).is_some()
    }

    pub(crate) fn all_volumes(&self) -> Vec<MappedDirectory> {
        self.volumes
            .iter()
            .cloned()
            .chain(self.pre_opened_directories.iter().map(|d| MappedDirectory {
                host: d.clone(),
                guest: d.to_str().expect("must be a valid path string").to_string(),
            }))
            .chain(self.mapped_dirs.iter().cloned())
            .collect_vec()
    }

    pub fn prepare(
        &self,
        module: &Module,
        program_name: String,
        args: Vec<String>,
        rt: Arc<dyn Runtime + Send + Sync>,
    ) -> Result<WasiEnvBuilder> {
        let args = args.into_iter().map(|arg| arg.into_bytes());

        let map_commands = self
            .map_commands
            .iter()
            .map(|map| map.split_once('=').unwrap())
            .map(|(a, b)| (a.to_string(), b.to_string()))
            .collect::<HashMap<_, _>>();

        let mut uses = Vec::new();
        for name in &self.uses {
            let specifier = PackageSpecifier::from_str(name)
                .with_context(|| format!("Unable to parse \"{name}\" as a package specifier"))?;
            let pkg = {
                let inner_rt = rt.clone();
                rt.task_manager()
                    .spawn_and_block_on(async move {
                        BinaryPackage::from_registry(&specifier, &*inner_rt).await
                    })
                    .with_context(|| format!("Unable to load \"{name}\""))??
            };
            uses.push(pkg);
        }

        let mut builder = WasiEnv::builder(program_name)
            .runtime(Arc::clone(&rt))
            .args(args)
            .envs(self.resolved_env_vars()?)
            .uses(uses)
            .map_commands(map_commands);

        let mut builder = {
            let mount_fs = RootFileSystemBuilder::new()
                .with_tty(Box::new(DeviceFile::new(__WASI_STDIN_FILENO)))
                .build();
            let (have_current_dir, mapped_dirs) = self.build_mapped_directories(false)?;
            let mut root_layers: Vec<Arc<dyn FileSystem + Send + Sync>> = Vec::new();

            for mapped in mapped_dirs {
                let MountedDirectory { guest, fs } = MountedDirectory::from(mapped);
                if guest == "/" {
                    root_layers.push(fs);
                } else {
                    mount_fs.mount(&guest, Arc::new(fs))?;
                }
            }

            if !root_layers.is_empty() {
                let existing_root = mount_fs
                    .filesystem_at(Path::new("/"))
                    .expect("root fs builder should always mount /");
                mount_fs.set_mount(
                    Path::new("/"),
                    Arc::new(OverlayFileSystem::new(
                        ArcFileSystem::new(existing_root),
                        root_layers,
                    )),
                )?;
            };

            if let Some(cwd) = self.cwd.as_ref() {
                if !cwd.starts_with("/") {
                    bail!("The argument to --cwd must be an absolute path");
                }
                builder = builder.current_dir(cwd.clone());
            }

            // Open the root of the new filesystem
            builder = builder
                .mount_fs(mount_fs)
                .preopen_dir(Path::new("/"))
                .unwrap();

            let dot_path = if have_current_dir {
                PathBuf::from(MAPPED_CURRENT_DIR_DEFAULT_PATH)
            } else {
                PathBuf::from("/")
            };

            builder.add_preopen_build(|p| {
                p.directory(&dot_path)
                    .alias(".")
                    .read(true)
                    .write(true)
                    .create(true)
            })?;

            builder
        };

        *builder.capabilities_mut() = self.capabilities();

        #[cfg(feature = "journal")]
        {
            for trigger in self.snapshot_on.iter().cloned() {
                builder.add_snapshot_trigger(trigger);
            }
            if let Some(interval) = self.snapshot_interval {
                builder.with_snapshot_interval(std::time::Duration::from_millis(interval));
            }
            if self.stop_after_snapshot {
                builder.with_stop_running_after_snapshot(true);
            }
            let (r, w) = self.build_journals()?;
            for journal in r {
                builder.add_read_only_journal(journal);
            }
            for journal in w {
                builder.add_writable_journal(journal);
            }
            builder.with_skip_stdio_during_bootstrap(self.skip_stdio_during_bootstrap);
        }

        Ok(builder)
    }

    #[cfg(feature = "journal")]
    #[allow(clippy::type_complexity)]
    pub fn build_journals(
        &self,
    ) -> anyhow::Result<(Vec<Arc<DynReadableJournal>>, Vec<Arc<DynJournal>>)> {
        let mut readable = Vec::new();
        for journal in self.read_only_journals.clone() {
            if matches!(std::fs::metadata(&journal), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
            {
                bail!("Read-only journal file does not exist: {journal:?}");
            }

            readable
                .push(Arc::new(LogFileJournal::new_readonly(journal)?) as Arc<DynReadableJournal>);
        }

        let mut writable = Vec::new();
        for journal in self.writable_journals.clone() {
            if self.enable_compaction {
                let mut journal = CompactingLogFileJournal::new(journal)?;
                if !self.without_compact_on_drop {
                    journal = journal.with_compact_on_drop()
                }
                if self.with_compact_on_growth.is_normal() && self.with_compact_on_growth != 0f32 {
                    journal = journal.with_compact_on_factor_size(self.with_compact_on_growth);
                }
                writable.push(Arc::new(journal) as Arc<DynJournal>);
            } else {
                writable.push(Arc::new(LogFileJournal::new(journal)?));
            }
        }
        Ok((readable, writable))
    }

    #[cfg(not(feature = "journal"))]
    pub fn build_journals(&self) -> anyhow::Result<Vec<Arc<DynJournal>>> {
        Ok(Vec::new())
    }

    pub fn build_mapped_directories(
        &self,
        is_wasix: bool,
    ) -> Result<(bool, Vec<MappedDirectory>), anyhow::Error> {
        let mut mapped_dirs = Vec::new();

        // Process the --volume flag.
        let mut have_current_dir = false;
        for MappedDirectory { host, guest } in &self.all_volumes() {
            let resolved_host = host.canonicalize().with_context(|| {
                format!(
                    "could not canonicalize path for argument '--volume {}:{}'",
                    host.display(),
                    guest,
                )
            })?;

            if guest == "/" && is_wasix {
                // Note: it appears we canonicalize the path before this point and showing the value of
                // `host` in the error message may throw users off, so we use a placeholder.
                tracing::warn!(
                    "Mounting on the guest's virtual root with --volume <HOST_DIR>:/ breaks WASIX modules' filesystems"
                );
            }

            let mapping = if guest == "." {
                if have_current_dir {
                    bail!(
                        "Cannot pre-open the current directory twice: '--volume=.' must only be specified once"
                    );
                }
                have_current_dir = true;

                let host = if host == Path::new(".") {
                    std::env::current_dir().context("could not determine current directory")?
                } else {
                    host.clone()
                };
                MappedDirectory {
                    host: resolved_host,
                    guest: if is_wasix {
                        MAPPED_CURRENT_DIR_DEFAULT_PATH.to_string()
                    } else {
                        "/".to_string()
                    },
                }
            } else {
                MappedDirectory {
                    host: resolved_host,
                    guest: guest.clone(),
                }
            };
            mapped_dirs.push(mapping);
        }

        Ok((have_current_dir, mapped_dirs))
    }

    /// The directories of `--volume-ro` as mounts that only read, and after them those of `--folder`.
    pub fn build_mounts(&self) -> Result<Vec<MountedDirectory>, anyhow::Error> {
        let mounts = self.read_only_volumes.iter().map(read_only_mount);
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        let mounts = mounts.chain(self.folders.iter().map(HandedFolder::mount));
        mounts.collect()
    }

    pub fn build_mapped_commands(&self) -> Result<Vec<MappedCommand>, anyhow::Error> {
        self.map_commands
            .iter()
            .map(|item| {
                let (a, b) = item.split_once('=').with_context(|| {
                    format!(
                        "Invalid --map-command flag: expected <ALIAS>=<HOST_PATH>, got '{item}'"
                    )
                })?;

                let a = a.trim();
                let b = b.trim();

                if a.is_empty() {
                    bail!("Invalid --map-command flag - alias cannot be empty: '{item}'");
                }
                // TODO(theduke): check if host command exists, and canonicalize PathBuf.
                if b.is_empty() {
                    bail!("Invalid --map-command flag - host path cannot be empty: '{item}'");
                }

                Ok(MappedCommand {
                    alias: a.to_string(),
                    target: b.to_string(),
                })
            })
            .collect::<Result<Vec<_>, anyhow::Error>>()
    }

    pub fn capabilities(&self) -> Capabilities {
        let mut caps = Capabilities::default();

        if self.http_client {
            caps.http_client = wasmer_wasix::http::HttpClientCapabilityV1::new_allow_all();
        }

        if let Some(enable_async_threads) = self.enable_async_threads {
            caps.threading.enable_asynchronous_threading = enable_async_threads;
        }
        caps.threading.enable_exponential_cpu_backoff =
            self.enable_cpu_backoff.map(Duration::from_millis);
        caps.threading.enable_cow_fork = self.cow_fork;
        #[cfg(unix)]
        {
            caps.imports = self.imports.clone();
        }

        caps
    }

    pub fn prepare_runtime<I>(
        &self,
        engine: Engine,
        env: &WasmerEnv,
        rt_or_handle: I,
        preferred_webc_version: webc::Version,
        compiler_debug_dir_used: bool,
    ) -> Result<impl Runtime + Send + Sync + use<I>>
    where
        I: Into<RuntimeOrHandle>,
    {
        let tokio_task_manager = Arc::new(TokioTaskManager::new(rt_or_handle.into()));
        let mut rt = PluggableRuntime::new(tokio_task_manager.clone());

        #[cfg(unix)]
        if let Some(line) = &self.net_line {
            rt.set_networking_implementation(network_line(line)?);
        }
        match (self.net_via, &self.networking) {
            (Some(door), _) => {
                rt.set_networking_implementation(network_via(door, self.net_loopback.as_deref())?)
            }
            (None, Some(Net::Host)) => rt.set_networking_implementation(LocalNetworking::default()),
            (None, Some(Net::Rules(rules))) => {
                rt.set_networking_implementation(LocalNetworking::with_ruleset(rules.clone()))
            }
            // `PluggableRuntime::new` has none
            (None, None) => &mut rt,
        };

        #[cfg(feature = "journal")]
        {
            let (r, w) = self.build_journals()?;
            for journal in r {
                rt.add_read_only_journal(journal);
            }
            for journal in w {
                rt.add_writable_journal(journal);
            }
        }

        if !self.no_tty {
            let tty = Arc::new(SysTty);
            tty.reset();
            rt.set_tty(tty);
        }

        let client =
            wasmer_wasix::http::default_http_client().context("No HTTP client available")?;
        let client = Arc::new(client);

        let package_loader = self
            .prepare_package_loader(env, client.clone())
            .context("Unable to prepare the package loader")?;

        let registry = self.prepare_source(env, client, preferred_webc_version)?;

        if !self.disable_cache && !compiler_debug_dir_used {
            self.set_module_cache(&mut rt, env, tokio_task_manager)?;
        }

        rt.set_package_loader(package_loader)
            .set_source(registry)
            .set_engine(engine);

        Ok(rt)
    }

    /// Where the features that a module needs are remembered. With `--compiled` they are found again at each start, because the
    /// program that starts this one keeps the folders then.
    pub(super) fn features_dir<'a>(&self, env: &'a WasmerEnv) -> Option<&'a Path> {
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if self.compiled.is_some() {
            return None;
        }
        Some(env.cache_dir())
    }

    /// Compiled modules stay in memory, and the first time they come from the folder of `--compiled` or from the cache folder.
    fn set_module_cache(
        &self,
        rt: &mut PluggableRuntime,
        env: &WasmerEnv,
        tasks: Arc<TokioTaskManager>,
    ) -> Result<()> {
        let memory = wasmer_wasix::runtime::module_cache::in_memory();
        #[cfg(any(target_os = "linux", target_os = "macos"))]
        if let Some(folder) = &self.compiled {
            let handed = folder
                .try_clone()
                .and_then(|folder| HandedCache::new(folder, tasks))
                .context("--compiled")?;
            rt.set_module_cache(memory.with_fallback(handed));
            return Ok(());
        }
        let folder = env.cache_dir().join("compiled");
        rt.set_module_cache(memory.with_fallback(FileSystemCache::new(folder, tasks)));
        Ok(())
    }

    /// Helper function for instantiating a module with Wasi imports for the `Run` command.
    pub fn instantiate(
        &self,
        module: &Module,
        module_hash: ModuleHash,
        program_name: String,
        args: Vec<String>,
        runtime: Arc<dyn Runtime + Send + Sync>,
        store: &mut Store,
    ) -> Result<(WasiFunctionEnv, Instance)> {
        let builder = self.prepare(module, program_name, args, runtime)?;
        let (instance, wasi_env) = builder.instantiate_ext(module.clone(), module_hash, store)?;

        Ok((wasi_env, instance))
    }

    pub fn for_binfmt_interpreter() -> Result<Self> {
        let dir = std::env::var_os("WASMER_BINFMT_MISC_PREOPEN")
            .map(Into::into)
            .unwrap_or_else(|| PathBuf::from("."));
        Ok(Self {
            deny_multiple_wasi_versions: true,
            env_vars: std::env::vars_os()
                .map(|(name, value)| Ok((utf8_env_part(name)?, utf8_env_part(value)?)))
                .collect::<Result<_>>()?,
            volumes: vec![MappedDirectory {
                host: dir.clone(),
                guest: dir
                    .to_str()
                    .expect("dir must be a valid string")
                    .to_string(),
            }],
            ..Self::default()
        })
    }

    fn prepare_package_loader(
        &self,
        env: &WasmerEnv,
        client: Arc<dyn HttpClient + Send + Sync>,
    ) -> Result<BuiltinPackageLoader> {
        let checkout_dir = env.cache_dir().join("checkouts");
        let tokens = tokens_by_authority(env)?;

        let loader = BuiltinPackageLoader::new()
            .with_cache_dir(checkout_dir)
            .with_shared_http_client(client)
            .with_tokens(tokens);

        Ok(loader)
    }

    fn prepare_source(
        &self,
        env: &WasmerEnv,
        client: Arc<dyn HttpClient + Send + Sync>,
        preferred_webc_version: webc::Version,
    ) -> Result<MultiSource> {
        let mut source = MultiSource::default();

        // Local packages go first so they override the registry. A directory
        // is served on demand as a local registry; a single file is loaded
        // eagerly under its manifest id.
        let mut preloaded = InMemorySource::new();
        for path in &self.include_webcs {
            if path.is_dir() {
                source.add_source(LocalRegistrySource::new(path)?);
            } else {
                preloaded
                    .add_webc(path)
                    .with_context(|| format!("Unable to load \"{}\"", path.display()))?;
            }
        }
        source.add_source(preloaded);

        // Drop the registry/web sources offline. Their network errors bubble out
        // of the merging MultiSource and abort resolution even when a local
        // source already matched.
        if !self.offline {
            let graphql_endpoint = self.graphql_endpoint(env)?;
            let cache_dir = registry_query_cache_dir(env.cache_dir(), &graphql_endpoint);
            let mut wapm_source = BackendSource::new(graphql_endpoint, Arc::clone(&client))
                .with_local_cache(cache_dir, WAPM_SOURCE_CACHE_TIMEOUT)
                .with_preferred_webc_version(preferred_webc_version);
            if let Some(token) = env
                .config()?
                .registry
                .get_login_token_for_registry(wapm_source.registry_endpoint().as_str())
            {
                wapm_source = wapm_source.with_auth_token(token);
            }
            source.add_source(wapm_source);

            let cache_dir = env.cache_dir().join("downloads");
            source.add_source(WebSource::new(cache_dir, client));
        }

        source.add_source(FileSystemSource::default());

        Ok(source)
    }

    fn graphql_endpoint(&self, env: &WasmerEnv) -> Result<Url> {
        if let Ok(endpoint) = env.registry_endpoint() {
            return Ok(endpoint);
        }

        let config = env.config()?;
        let graphql_endpoint = config.registry.get_graphql_url();
        let graphql_endpoint = graphql_endpoint
            .parse()
            .with_context(|| format!("Unable to parse \"{graphql_endpoint}\" as a URL"))?;

        Ok(graphql_endpoint)
    }
}

fn parse_registry(r: &str) -> Result<Url> {
    UserRegistry::from(r).graphql_endpoint()
}

fn tokens_by_authority(env: &WasmerEnv) -> Result<HashMap<String, String>> {
    let mut tokens = HashMap::new();
    let config = env.config()?;

    for credentials in config.registry.tokens {
        if let Ok(url) = Url::parse(&credentials.registry)
            && url.has_authority()
        {
            tokens.insert(url.authority().to_string(), credentials.token);
        }
    }

    if let (Ok(current_registry), Some(token)) = (env.registry_endpoint(), env.token())
        && current_registry.has_authority()
    {
        tokens.insert(current_registry.authority().to_string(), token);
    }

    // Note: The global wasmer.toml config file stores URLs for the GraphQL
    // endpoint, however that's often on the backend (i.e.
    // https://registry.wasmer.io/graphql) and we also want to use the same API
    // token when sending requests to the frontend (e.g. downloading a package
    // using the `Accept: application/webc` header).
    //
    // As a workaround to avoid needing to query *all* backends to find out
    // their frontend URL every time the `wasmer` CLI runs, we'll assume that
    // when a backend is called something like `registry.wasmer.io`, the
    // frontend will be at `wasmer.io`. This works everywhere except for people
    // developing the backend locally... Sorry, Ayush.

    let mut frontend_tokens = HashMap::new();
    for (hostname, token) in &tokens {
        if let Some(frontend_url) = hostname.strip_prefix("registry.")
            && !tokens.contains_key(frontend_url)
        {
            frontend_tokens.insert(frontend_url.to_string(), token.clone());
        }
    }
    tokens.extend(frontend_tokens);

    Ok(tokens)
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use std::os::fd::AsRawFd;

    use super::*;

    fn net(words: &[&str]) -> std::result::Result<Option<Net>, String> {
        wasi(words).map(|wasi| wasi.networking)
    }

    fn wasi(words: &[&str]) -> std::result::Result<Wasi, String> {
        #[derive(Parser)]
        struct Line {
            #[clap(flatten)]
            wasi: Wasi,
        }
        Line::try_parse_from([&["run"], words].concat())
            .map(|line| line.wasi)
            .map_err(|why| why.to_string())
    }

    /// Counts what it is asked for, and answers nobody.
    #[derive(Debug, Default)]
    struct Asked(std::sync::atomic::AtomicUsize);

    impl HttpClient for Asked {
        fn request(
            &self,
            request: wasmer_wasix::http::HttpRequest,
        ) -> futures::future::BoxFuture<'_, Result<wasmer_wasix::http::HttpResponse>> {
            self.0.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            Box::pin(async move { bail!("{} has no answer in this test", request.url) })
        }
    }

    /// `--use https://...` and `--use owner/name` are fetched by the engine itself, not by the
    /// guest, so the rules of `--net` do not hold for them. `--offline` does.
    #[tokio::test(flavor = "multi_thread")]
    async fn with_offline_the_engine_asks_nobody_for_a_package() {
        let dir = tempfile::tempdir().unwrap();
        let env = WasmerEnv::new(
            dir.path().to_path_buf(),
            dir.path().join("cache"),
            None,
            None,
        );
        for package in ["https://packages.example/x.webc", "owner/name@1.0.0"] {
            let package: PackageSpecifier = package.parse().unwrap();
            for offline in [true, false] {
                let client = Arc::new(Asked::default());
                let wasi = Wasi {
                    offline,
                    ..Wasi::default()
                };
                let source = wasi
                    .prepare_source(&env, client.clone(), webc::Version::V3)
                    .unwrap();

                assert!(source.query(&package).await.is_err(), "{package}");

                let asked = client.0.load(std::sync::atomic::Ordering::SeqCst);
                assert_eq!(asked == 0, offline, "{package}: asked {asked} times");
            }
        }
    }

    #[test]
    fn the_guest_has_the_network_that_the_command_line_names() {
        assert!(net(&[]).unwrap().is_none(), "no option, no network");
        assert!(matches!(net(&["--net=host"]), Ok(Some(Net::Host))));
        let rules = net(&["--net=ipv4:allow=127.0.0.1:80/out"]).unwrap();
        let Some(Net::Rules(rules)) = rules else {
            panic!("{rules:?} are no rules")
        };
        let address = |text: &str| text.parse::<std::net::SocketAddr>().unwrap();
        let out = virtual_net::ruleset::Direction::Outbound;
        assert!(rules.allows_socket(address("127.0.0.1:80"), out));
        assert!(!rules.allows_socket(address("127.0.0.1:81"), out));
        for words in [&["--net"][..], &["--net="], &["--net= "]] {
            let why = net(words).unwrap_err();
            assert!(
                why.contains("--net=RULES") && why.contains("--net=host"),
                "{words:?}: {why}"
            );
        }
        assert!(
            net(&["--net=everything"]).is_err(),
            "a word that is no rule"
        );
        assert!(net(&["--net=host", "--net-via=127.0.0.1:9"]).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn a_line_is_the_only_network_of_the_guest() {
        let (ours, _theirs) = std::os::unix::net::UnixStream::pair().unwrap();
        let line = format!("--net-line={}", ours.as_raw_fd());
        assert!(net(&[&line]).is_ok());
        for other in ["--net=host", "--net-via=127.0.0.1:9"] {
            assert!(net(&[other, &line]).is_err(), "{other}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn the_guest_gets_the_list_of_imports_that_the_handle_holds() {
        use std::io::{Seek, Write};
        let imports = |content: &str| {
            let mut list = tempfile::tempfile().unwrap();
            list.write_all(content.as_bytes()).unwrap();
            list.rewind().unwrap();
            wasi(&[&format!("--imports={}", list.as_raw_fd())]).map(|wasi| wasi.capabilities())
        };

        let capabilities = imports("wasix_32v1.sock_open\n").unwrap();
        let allowed = capabilities.imports.unwrap();
        assert!(allowed.contains("wasix_32v1", "sock_open"));
        assert!(!allowed.contains("wasix_32v1", "sock_open_raw"));

        let why = imports("").unwrap_err();
        assert!(why.contains("list of imports is empty"), "{why}");
        let why = imports("everything\n").unwrap_err();
        assert!(why.contains("line 1"), "{why}");
        // a runner that forgot to hand the list over
        let why = wasi(&["--imports=2147483647"]).unwrap_err();
        assert!(why.contains("without such a handle"), "{why}");
    }

    #[test]
    fn env_file_is_merged_and_explicit_env_wins() {
        let temporary = tempfile::tempdir().unwrap();
        let path = temporary.path().join("runtime.env");
        std::fs::write(&path, "FROM_FILE=yes\nSHARED=file\n").unwrap();
        let wasi = Wasi {
            env_file: Some(path),
            env_vars: vec![("SHARED".to_owned(), "explicit".to_owned())],
            ..Default::default()
        };

        assert_eq!(
            wasi.resolved_env_vars().unwrap(),
            [
                ("FROM_FILE".to_owned(), "yes".to_owned()),
                ("SHARED".to_owned(), "explicit".to_owned()),
            ]
        );
    }
}
