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

    let (funct, takes_sigchld) = {
        let env_inner = env.inner();
        let instance = &env_inner.main_module_instance_handles().instance;
        (
            crate::state::SignalCallback::lookup(instance, &ctx, &name),
            exports_signal_defaults_safe(&instance.exports),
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
    ctx.data().process.lock().takes_sigchld = takes_sigchld;

    WasiEnv::do_pending_operations(&mut ctx)?;

    Ok(())
}

/// The export with which a program says that its libc can take a signal that it
/// has no handler for: the default action, or none for an ignored one.
///
/// wasix-libc up to v2026-10-02.1 registers its callback in every program, and
/// its dispatcher calls a null handler for such a signal: the program traps with
/// "uninitialized element". It is not sent SIGCHLD.
pub const SIGNAL_DEFAULTS_SAFE_EXPORT: &str = "__wasix_signal_defaults_safe";

fn exports_signal_defaults_safe(exports: &wasmer::Exports) -> bool {
    matches!(
        exports.get_extern(SIGNAL_DEFAULTS_SAFE_EXPORT),
        Some(wasmer::Extern::Function(_))
    )
}

#[cfg(all(test, not(target_arch = "wasm32")))]
mod tests {
    use super::*;
    use wasmer::{Instance, Module, Store, imports};

    #[test]
    fn only_a_function_of_that_name_makes_a_program_take_sigchld() {
        for (export, takes) in [
            (
                format!(r#"(func (export "{SIGNAL_DEFAULTS_SAFE_EXPORT}"))"#),
                true,
            ),
            (
                format!(r#"(global (export "{SIGNAL_DEFAULTS_SAFE_EXPORT}") i32 (i32.const 1))"#),
                false,
            ),
            (String::new(), false),
        ] {
            let mut store = Store::default();
            let wat =
                format!(r#"(module (func (export "__wasm_signal") (param i32)) {export})"#);
            let module = Module::new(&store, wat).unwrap();
            let instance = Instance::new(&mut store, &module, &imports! {}).unwrap();
            assert_eq!(exports_signal_defaults_safe(&instance.exports), takes);
        }
    }
}
