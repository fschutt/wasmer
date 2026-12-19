//! Types shared by the compiler and the VM for unwinding and rewinding the
//! wasm stack.
//!
//! A compiler that supports it instruments the functions that can reach an
//! *unwind import*. The host starts an unwind inside such an import. Every
//! frame on the wasm stack then saves its locals and operand stack and
//! returns. A rewind enters the same functions again and each one takes its
//! frame back.
//!
//! The layout below is what instrumented code and the VM agree on.

use crate::{ExportIndex, FunctionIndex, ImportIndex, ModuleInfo, StoreId, Type};
use std::fmt;
use std::sync::Arc;
use thiserror::Error;

/// Value of the state word while the wasm stack runs normally.
pub const UNWIND_STATE_NORMAL: u32 = 0;
/// Value of the state word while the wasm stack unwinds to the host.
pub const UNWIND_STATE_UNWINDING: u32 = 1;
/// Value of the state word while the wasm stack rewinds.
pub const UNWIND_STATE_REWINDING: u32 = 2;

/// Offset of the state word in the store's unwind state.
pub const UNWIND_STATE_WORD_OFFSET: i32 = 0;

/// Offset of the site index (`u32`) in a saved frame.
pub const UNWIND_FRAME_SITE_OFFSET: i32 = 0;
/// Offset of the payload size in bytes (`u32`) in a saved frame.
pub const UNWIND_FRAME_PAYLOAD_SIZE_OFFSET: i32 = 4;
/// Offset of the payload in a saved frame.
pub const UNWIND_FRAME_PAYLOAD_OFFSET: i32 = 16;

/// Flag of a saved frame: it may hold a host pointer (a `funcref` or an
/// `externref`), so it is only valid in the store that saved it.
pub const UNWIND_FRAME_FLAG_STORE_BOUND: u32 = 1;

/// Flag of a call of `unwind_push`: the caller is not instrumented and cannot
/// save a frame. The stack was unwinding when a call returned to it.
pub const UNWIND_FRAME_FLAG_NOT_A_SITE: u32 = 2;

/// The largest payload of one frame, in bytes.
pub const UNWIND_FRAME_MAX_PAYLOAD: u32 = 1 << 26;

/// Export by which a module instrumented by binaryen's asyncify pass is
/// recognised. Such a module unwinds itself and is not instrumented again.
pub const ASYNCIFY_START_UNWIND_EXPORT: &str = "asyncify_start_unwind";

/// Imported functions through which the wasm stack may unwind.
///
/// A call of such an import may come back with the stack unwinding: the
/// import started the unwind, or it leads to code that did.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct UnwindImport {
    /// The module namespace of the import.
    pub module: String,
    /// The name of the import. `None` stands for every function import of
    /// the namespace.
    pub name: Option<String>,
    /// When set, the entry counts only in a module that has a custom section
    /// of this name. Such a module is instrumented even when it imports no
    /// function of the namespace.
    pub custom_section: Option<String>,
}

impl UnwindImport {
    /// Creates the description of an import that may start an unwind.
    pub fn new(module: impl Into<String>, name: impl Into<String>) -> Self {
        Self {
            module: module.into(),
            name: Some(name.into()),
            custom_section: None,
        }
    }

    /// Describes every function import of the namespace `module`, in the
    /// modules that have the custom section `custom_section`.
    ///
    /// This fits a module that is linked to other modules at run time. Each
    /// of its function imports may lead to code of another module, and so to
    /// an unwind. Its own code may also be entered from another module while
    /// it imports nothing, so it is always instrumented.
    pub fn namespace_in_modules_with(
        module: impl Into<String>,
        custom_section: impl Into<String>,
    ) -> Self {
        Self {
            module: module.into(),
            name: None,
            custom_section: Some(custom_section.into()),
        }
    }

    /// Whether the entry counts in `module`.
    fn applies_to(&self, module: &ModuleInfo) -> bool {
        self.custom_section
            .as_ref()
            .is_none_or(|section| module.custom_sections.contains_key(section))
    }

    /// Whether the entry names the import `namespace.field`.
    fn names(&self, namespace: &str, field: &str) -> bool {
        self.module == namespace && self.name.as_ref().is_none_or(|name| name == field)
    }
}

/// Packs the identity of a function for the frame check.
///
/// The low half is a tag of the module, the high half the index of the
/// function in it.
pub fn unwind_frame_ident(module_tag: u32, func_index: u32) -> u64 {
    u64::from(module_tag) | (u64::from(func_index) << 32)
}

/// The function imports of `module` that are named in `imports`, when the
/// module is to be instrumented.
///
/// The result is `None` when no entry of `imports` asks for unwind code in
/// this module. It is also `None` when the module carries binaryen's asyncify
/// exports: that module unwinds itself.
pub fn resolve_unwind_imports(
    module: &ModuleInfo,
    imports: &[UnwindImport],
) -> Option<Vec<FunctionIndex>> {
    let has_asyncify = matches!(
        module.exports.get(ASYNCIFY_START_UNWIND_EXPORT),
        Some(ExportIndex::Function(_))
    );
    if has_asyncify {
        return None;
    }
    let imports: Vec<&UnwindImport> = imports
        .iter()
        .filter(|import| import.applies_to(module))
        .collect();
    // An entry that is bound to a custom section asks for unwind code in
    // every module that has the section.
    let always = imports.iter().any(|import| import.custom_section.is_some());
    let mut roots = Vec::new();
    for (key, index) in module.imports.iter() {
        let ImportIndex::Function(func_index) = index else {
            continue;
        };
        let listed = imports
            .iter()
            .any(|import| import.names(&key.module, &key.field));
        if listed && !roots.contains(func_index) {
            roots.push(*func_index);
        }
    }
    (always || !roots.is_empty()).then_some(roots)
}

/// Whether `module` was instrumented so that its import `namespace.name` can
/// start an unwind.
pub fn module_unwinds_through(module: &ModuleInfo, namespace: &str, name: &str) -> bool {
    let Some(roots) = module.unwind_imports.as_ref() else {
        return false;
    };
    module.imports.iter().any(|(key, index)| {
        let ImportIndex::Function(func_index) = index else {
            return false;
        };
        key.module == namespace && key.field == name && roots.contains(func_index)
    })
}

/// What the wasm stack of a store is doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UnwindPhase {
    /// The wasm stack runs normally.
    Normal,
    /// The wasm stack unwinds to the host.
    Unwinding,
    /// The wasm stack rewinds.
    Rewinding,
}

impl UnwindPhase {
    /// The phase a state word stands for.
    pub fn from_state_word(word: u32) -> Option<Self> {
        match word {
            UNWIND_STATE_NORMAL => Some(Self::Normal),
            UNWIND_STATE_UNWINDING => Some(Self::Unwinding),
            UNWIND_STATE_REWINDING => Some(Self::Rewinding),
            _ => None,
        }
    }

    /// The state word of this phase.
    pub fn state_word(self) -> u32 {
        match self {
            Self::Normal => UNWIND_STATE_NORMAL,
            Self::Unwinding => UNWIND_STATE_UNWINDING,
            Self::Rewinding => UNWIND_STATE_REWINDING,
        }
    }
}

impl fmt::Display for UnwindPhase {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Normal => "running",
            Self::Unwinding => "unwinding",
            Self::Rewinding => "rewinding",
        })
    }
}

/// Why an unwind or a rewind of the wasm stack failed.
#[derive(Error, Debug, Clone, PartialEq, Eq)]
pub enum UnwindError {
    /// The store belongs to a backend that cannot unwind the wasm stack.
    #[error("this store cannot unwind the wasm stack")]
    Unsupported,
    /// The wasm stack is in another phase than the operation needs.
    #[error("the wasm stack is {found}, the operation needs it {expected}")]
    WrongPhase {
        /// The phase the operation needs.
        expected: UnwindPhase,
        /// The phase the store is in.
        found: UnwindPhase,
    },
    /// A function asked for a frame larger than the limit.
    #[error("a stack frame of {size} bytes is over the limit")]
    FrameTooLarge {
        /// The payload size the function asked for, in bytes.
        size: u32,
    },
    /// The unwind reached code that cannot save its frame.
    #[error("the unwind passed through function {func_index}, which cannot save its frame there")]
    NotInstrumented {
        /// The index of the function in its module.
        func_index: u32,
    },
    /// A function was entered during a rewind, but no saved frame is left.
    #[error("function {func_index} rewinds, but no saved frame is left")]
    NoFrame {
        /// The index of the function in its module.
        func_index: u32,
    },
    /// The next saved frame belongs to another function.
    #[error("function {func_index} rewinds, but the next frame is of function {found_func_index}")]
    FrameMismatch {
        /// The index of the function that asked for its frame.
        func_index: u32,
        /// The index of the function that saved the frame.
        found_func_index: u32,
    },
    /// The rewind reached its end, but saved frames are left.
    #[error("the rewind ended with {count} saved frames left")]
    FramesLeft {
        /// The number of frames that were not taken back.
        count: usize,
    },
    /// The snapshot holds host pointers and was saved by another store.
    #[error("the stack snapshot holds host references of another store")]
    StoreBound,
    /// The target store already holds exception objects.
    #[error("the store already holds exception objects")]
    ExceptionsPresent,
    /// An exception of the snapshot has no matching tag in the target store.
    #[error("exception tag {tag} is missing or differs in this store")]
    TagMismatch {
        /// The index of the tag in the store.
        tag: u32,
    },
}

/// One saved frame of the wasm stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnwindFrame {
    /// The identity of the function, see [`unwind_frame_ident`].
    pub ident: u64,
    /// The `UNWIND_FRAME_FLAG_*` bits of the frame.
    pub flags: u32,
    /// The frame as instrumented code reads it: header, then payload.
    pub data: Box<[u128]>,
}

/// One exception object of the store that saved a snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnwindException {
    /// The index of the exception's tag in the store.
    pub tag: u32,
    /// The parameter types of the tag.
    pub params: Box<[Type]>,
    /// The payload of the exception, one raw value per parameter.
    pub payload: Box<[u128]>,
}

#[derive(Debug, PartialEq, Eq)]
struct UnwindSnapshotInner {
    store: StoreId,
    frames: Vec<UnwindFrame>,
    exceptions: Vec<UnwindException>,
    store_bound: bool,
}

/// The wasm stack of a store, as saved by an unwind.
///
/// A rewind in the same store continues where the unwind began. A rewind in
/// another store does the same, when that store was set up like the first
/// one: the same modules instantiated in the same order, with a copy of the
/// memories, tables and globals.
///
/// Cloning is cheap: the clones share the saved frames.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UnwindSnapshot {
    inner: Arc<UnwindSnapshotInner>,
}

impl UnwindSnapshot {
    /// Builds a snapshot from its parts.
    ///
    /// `frames` are in the order they were saved, the innermost first.
    /// `exceptions` are all exception objects of the store, in the order of
    /// their indices.
    ///
    /// # Safety
    ///
    /// Instrumented code reads the frames back without checking the values in
    /// them. Each frame must have been saved by instrumented code of the
    /// function its `ident` names, and it must not have been changed since.
    pub unsafe fn from_parts(
        store: StoreId,
        frames: Vec<UnwindFrame>,
        exceptions: Vec<UnwindException>,
    ) -> Self {
        let frame_bound = frames
            .iter()
            .any(|frame| frame.flags & UNWIND_FRAME_FLAG_STORE_BOUND != 0);
        let exception_bound = exceptions.iter().any(|exception| {
            exception
                .params
                .iter()
                .any(|ty| matches!(ty, Type::FuncRef | Type::ExternRef))
        });
        Self {
            inner: Arc::new(UnwindSnapshotInner {
                store,
                frames,
                exceptions,
                store_bound: frame_bound || exception_bound,
            }),
        }
    }

    /// The store that saved this snapshot.
    pub fn store_id(&self) -> StoreId {
        self.inner.store
    }

    /// The saved frames, the innermost first.
    pub fn frames(&self) -> &[UnwindFrame] {
        &self.inner.frames
    }

    /// The exception objects of the store at the time of the unwind.
    pub fn exceptions(&self) -> &[UnwindException] {
        &self.inner.exceptions
    }

    /// Whether the snapshot may hold host pointers.
    ///
    /// Such a snapshot only rewinds in the store that saved it.
    pub fn is_store_bound(&self) -> bool {
        self.inner.store_bound
    }

    /// The size of the saved frames in bytes.
    pub fn frames_size(&self) -> usize {
        self.inner
            .frames
            .iter()
            .map(|frame| frame.data.len() * size_of::<u128>())
            .sum()
    }
}

#[cfg(test)]
#[path = "unwind_test.rs"]
mod tests;
