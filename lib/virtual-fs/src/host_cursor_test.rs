use std::io::{IoSlice, SeekFrom};
use std::path::Path;

use tempfile::TempDir;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::runtime::Handle;

use crate::host_fs::{File, FileSystem};
use crate::{FileSystem as _, OpenFileStat, VirtualFile};

type Opened = Box<dyn VirtualFile + Send + Sync + 'static>;

fn open(fs: &FileSystem, name: &str) -> Opened {
    fs.new_open_options()
        .read(true)
        .write(true)
        .create(true)
        .open(Path::new(name))
        .unwrap()
}

/// Numbers that come in no order, the same at each run.
struct Numbers(u64);

impl Numbers {
    fn below(&mut self, end: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % end
    }
}

/// What a file is and does, kept in memory.
#[derive(Default)]
struct Model {
    bytes: Vec<u8>,
    at: u64,
}

impl Model {
    fn write(&mut self, from: &[u8], appends: bool) {
        if appends {
            self.at = self.bytes.len() as u64;
        }
        let (start, end) = (self.at as usize, self.at as usize + from.len());
        if !from.is_empty() && self.bytes.len() < end {
            self.bytes.resize(end, 0);
        }
        if !from.is_empty() {
            self.bytes[start..end].copy_from_slice(from);
        }
        self.at = end as u64;
    }

    fn read(&mut self, len: usize) -> Vec<u8> {
        let start = (self.at as usize).min(self.bytes.len());
        let end = (start + len).min(self.bytes.len());
        self.at += (end - start) as u64;
        self.bytes[start..end].to_vec()
    }
}

async fn compare_with_model(file: &mut (dyn VirtualFile + Send + Sync), on_disk: &Path, seed: u64) {
    let mut numbers = Numbers(seed);
    let mut model = Model::default();
    let mut appends = false;
    for step in 0..4000u32 {
        match numbers.below(8) {
            0 => {
                appends = cfg!(unix) && numbers.below(2) == 0;
                assert_eq!(file.set_append(appends), appends);
            }
            1 | 2 => {
                let from = vec![step as u8; numbers.below(300) as usize];
                file.write_all(&from).await.unwrap();
                if !from.is_empty() {
                    model.write(&from, appends);
                }
            }
            3 => {
                let from = [step as u8; 40];
                let parts = [IoSlice::new(&from[..7]), IoSlice::new(&from[7..])];
                let count = file.write_vectored(&parts).await.unwrap();
                assert!(count > 0);
                model.write(&from[..count], appends);
            }
            4 => {
                let to = numbers.below(20_000);
                assert_eq!(file.seek(SeekFrom::Start(to)).await.unwrap(), to);
                model.at = to;
            }
            5 => {
                let by = numbers.below(400) as i64 - 200;
                match model.at.checked_add_signed(by) {
                    Some(to) => {
                        assert_eq!(file.seek(SeekFrom::Current(by)).await.unwrap(), to);
                        model.at = to;
                    }
                    None => {
                        file.seek(SeekFrom::Current(by)).await.unwrap_err();
                    }
                }
            }
            6 => {
                let len = model.bytes.len() as u64;
                let by = -(numbers.below(len + 1) as i64);
                model.at = len.checked_add_signed(by).unwrap();
                assert_eq!(file.seek(SeekFrom::End(by)).await.unwrap(), model.at);
            }
            _ => {
                let mut into = vec![0; numbers.below(500) as usize];
                let count = file.read(&mut into).await.unwrap();
                assert_eq!(into[..count], model.read(into.len()), "step {step}");
            }
        }
        assert_eq!(
            file.stream_position().await.unwrap(),
            model.at,
            "step {step}"
        );
    }
    assert!(std::fs::read(on_disk).unwrap() == model.bytes);
    assert_eq!(file.size(), model.bytes.len() as u64);
}

#[tokio::test(flavor = "current_thread")]
async fn a_file_opened_here_reads_and_writes_where_it_stands() {
    let temp = TempDir::new().unwrap();
    let fs = FileSystem::new(Handle::current(), temp.path()).unwrap();
    for seed in [3, 77, 4_000_037] {
        let name = format!("/own-{seed}");
        let mut file = open(&fs, &name);
        compare_with_model(&mut *file, &temp.path().join(&name[1..]), seed).await;
    }
}

#[tokio::test(flavor = "current_thread")]
async fn a_file_given_to_us_does_the_same() {
    let temp = TempDir::new().unwrap();
    let path = temp.path().join("given");
    let given = std::fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(&path)
        .unwrap();
    let mut file = File::new(Handle::current(), given, path.clone(), true, true, false);
    compare_with_model(&mut file, &path, 99).await;
}

/// The holder of the same descriptor goes on where the reader has stopped.
#[tokio::test(flavor = "current_thread")]
async fn the_place_of_a_file_given_to_us_is_that_of_its_descriptor() {
    use std::io::Read;

    let temp = TempDir::new().unwrap();
    let path = temp.path().join("given");
    std::fs::write(&path, "one two").unwrap();
    let mut held = std::fs::File::open(&path).unwrap();
    let given = held.try_clone().unwrap();
    let mut file = File::new(Handle::current(), given, path, true, false, false);

    let mut word = [0; 4];
    file.read_exact(&mut word).await.unwrap();
    assert_eq!(&word, b"one ");
    let mut rest = String::new();
    held.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, "two");
}

/// Two that append to one file never write over each other, and each stands behind what it wrote.
#[cfg(unix)]
#[tokio::test(flavor = "current_thread")]
async fn two_append_to_one_file() {
    let temp = TempDir::new().unwrap();
    let fs = FileSystem::new(Handle::current(), temp.path()).unwrap();
    let (mut one, mut two) = (open(&fs, "/log"), open(&fs, "/log"));
    assert!(one.set_append(true) && two.set_append(true));

    one.write_all(b"one").await.unwrap();
    two.write_all(b"second").await.unwrap();
    assert_eq!(one.stream_position().await.unwrap(), 3);
    assert_eq!(two.stream_position().await.unwrap(), 9);
    assert_eq!(one.write(b"").await.unwrap(), 0);
    assert_eq!(one.stream_position().await.unwrap(), 3);
    one.write_all(b"!").await.unwrap();
    assert_eq!(one.stream_position().await.unwrap(), 10);

    // Without the flag it writes where it stands again.
    assert!(!two.set_append(false));
    two.seek(SeekFrom::Start(0)).await.unwrap();
    two.write_all(b"ONE").await.unwrap();
    assert_eq!(
        std::fs::read_to_string(temp.path().join("log")).unwrap(),
        "ONEsecond!"
    );
}

#[tokio::test(flavor = "current_thread")]
async fn a_place_that_no_file_has_is_refused() {
    let temp = TempDir::new().unwrap();
    let fs = FileSystem::new(Handle::current(), temp.path()).unwrap();
    let mut file = open(&fs, "/file");
    file.write_all(b"text").await.unwrap();

    for to in [
        SeekFrom::Start(u64::MAX),
        SeekFrom::Current(-5),
        SeekFrom::End(-5),
    ] {
        file.seek(to).await.unwrap_err();
        assert_eq!(file.stream_position().await.unwrap(), 4, "{to:?} moved it");
    }
}

/// What `stat` says at once is what the questions say one by one.
fn asked_one_by_one(file: &(dyn VirtualFile + Send + Sync)) -> OpenFileStat {
    OpenFileStat {
        size: file.size(),
        accessed: file.last_accessed(),
        modified: file.last_modified(),
        created: file.created_time(),
        key: file.lock_key(),
        links: file.links(),
    }
}

#[tokio::test(flavor = "current_thread")]
async fn the_stat_of_an_open_file_is_all_that_can_be_asked_of_it() {
    let temp = TempDir::new().unwrap();
    let fs = FileSystem::new(Handle::current(), temp.path()).unwrap();
    let mut file = open(&fs, "/file");
    file.write_all(b"text").await.unwrap();

    let stat = file.stat().unwrap();
    assert_eq!(stat, asked_one_by_one(&*file));
    assert_eq!(stat.size, 4);
    #[cfg(unix)]
    assert_eq!(stat.links, Some(1));

    let read_only = crate::read_only_fs::ReadOnlyFileSystem::new(std::sync::Arc::new(fs.clone()));
    let file = read_only
        .new_open_options()
        .read(true)
        .open(Path::new("/file"))
        .unwrap();
    assert_eq!(file.stat().unwrap(), stat);
    assert_eq!(asked_one_by_one(&*file), stat);
}

/// A regular file has one descriptor, whatever is done with it.
#[cfg(target_os = "linux")]
#[tokio::test(flavor = "current_thread")]
async fn a_regular_file_has_one_descriptor() {
    let temp = TempDir::new().unwrap();
    let fs = FileSystem::new(Handle::current(), temp.path()).unwrap();
    let mut file = open(&fs, "/file");
    // The place is asked first: nothing has told yet that the file is a regular one.
    assert_eq!(file.stream_position().await.unwrap(), 0);
    file.write_all(b"text").await.unwrap();
    file.seek(SeekFrom::End(0)).await.unwrap();
    file.stat().unwrap();

    let path = std::fs::canonicalize(temp.path().join("file")).unwrap();
    let descriptors = std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .filter_map(|fd| std::fs::read_link(fd.ok()?.path()).ok())
        .filter(|target| *target == path)
        .count();
    assert_eq!(descriptors, 1);
}
