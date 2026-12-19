use super::*;
use crate::syscalls::*;

/// ### `callback_signal()`
/// Sets the callback to invoke signals
///
/// ### Parameters
///
/// * `name` - Name of the function that will be invoked
#[instrument(level = "trace", skip_all, fields(name = field::Empty, funct_is_some = field::Empty), ret)]
pub fn callback_signal<M: MemorySize>(
    mut ctx: FunctionEnvMut<'_, WasiEnv>,
    name: WasmPtr<u8, M>,
    name_len: M::Offset,
) -> Result<(), WasiError> {
    let env = ctx.data();
    let memory = unsafe { env.memory_view(&ctx) };
    let name = match name.read_utf8_string(&memory, name_len) {
        Ok(a) => a,
        Err(err) => {
            warn!(
                "failed to access memory that holds the name of the signal callback: {}",
                err
            );
            return Ok(());
        }
    };
    Span::current().record("name", name.as_str());

    let (funct, defaults_safe) = {
        let env_inner = env.inner();
        let exports = &env_inner.main_module_instance_handles().instance.exports;
        (
            exports.get_typed_function(&ctx, &name).ok(),
            exports_signal_defaults_safe(exports),
        )
    };
    Span::current().record("funct_is_some", funct.is_some());

    {
        let mut env_inner = ctx.data_mut().inner_mut();
        let inner = env_inner.main_module_instance_handles_mut();
        inner.signal = funct;
        inner.signal_set = true;
    }
    // Record it for the whole process: signals are delivered to every thread,
    // and the sibling threads have their own instances that never see the
    // registration above.
    ctx.data()
        .state
        .signal_handler_registered
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // SIGCHLD from an exiting child is sent only to a process whose libc
    // says it can take it
    ctx.data().process.set_signal_defaults_safe(defaults_safe);

    WasiEnv::do_pending_operations(&mut ctx)?;

    Ok(())
}

/// The export by which a module says that its libc can take a signal whose
/// disposition is the default or ignore.
///
/// wasix-libc up to v2026-10-02.1 registers its signal callback at startup
/// in every program, and its dispatcher then calls a NULL default handler
/// (and `SIG_IGN` as a function) for a signal the program never gave a
/// disposition. Such a program traps with "uninitialized element" on the
/// first SIGCHLD from a child. The runtime therefore sends SIGCHLD from an
/// exiting child only to a program that exports this function; a libc
/// with fixed dispatch exports it.
pub const SIGNAL_DEFAULTS_SAFE_EXPORT: &str = "__wasix_signal_defaults_safe";

/// Whether `exports` hold the function [`SIGNAL_DEFAULTS_SAFE_EXPORT`].
pub(crate) fn exports_signal_defaults_safe(exports: &wasmer::Exports) -> bool {
    matches!(
        exports.get_extern(SIGNAL_DEFAULTS_SAFE_EXPORT),
        Some(wasmer::Extern::Function(_))
    )
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use wasmer::{Instance, Module, Store, imports};

    use super::{SIGNAL_DEFAULTS_SAFE_EXPORT, exports_signal_defaults_safe};

    fn defaults_safe(wat: &str) -> bool {
        let mut store = Store::default();
        let module = Module::new(&store, wat).unwrap();
        let instance = Instance::new(&mut store, &module, &imports! {}).unwrap();
        exports_signal_defaults_safe(&instance.exports)
    }

    /// A module built against a stock wasix-libc exports only its signal
    /// callback: it is not sent SIGCHLD.
    #[test]
    fn a_stock_module_is_not_signal_defaults_safe() {
        assert!(!defaults_safe(
            r#"(module (func (export "__wasm_signal") (param i32)))"#
        ));
    }

    /// A module whose libc exports the marker function is sent SIGCHLD.
    #[test]
    fn a_module_with_the_marker_is_signal_defaults_safe() {
        let wat = format!(
            r#"(module
                 (func (export "__wasm_signal") (param i32))
                 (func (export "{SIGNAL_DEFAULTS_SAFE_EXPORT}")))"#
        );
        assert!(defaults_safe(&wat));
    }

    /// The marker has to be a function: a global of that name does not count.
    #[test]
    fn a_global_named_like_the_marker_does_not_count() {
        let wat = format!(
            r#"(module (global (export "{SIGNAL_DEFAULTS_SAFE_EXPORT}") i32 (i32.const 1)))"#
        );
        assert!(!defaults_safe(&wat));
    }
}
