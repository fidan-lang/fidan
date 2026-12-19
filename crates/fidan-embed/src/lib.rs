//! Safe Rust wrapper around the [`libfidan`] embedding C ABI.
//!
//! [`Vm`] evaluates Fidan source code or files and hands back a [`Value`].
//! Failures are reported as [`EmbedError`], so no raw pointers or manual
//! frees are needed on the Rust side.
//!
//! # Quick start
//!
//! ```
//! use fidan_embed::{EmbedError, Vm};
//!
//! fn main() -> Result<(), EmbedError> {
//!     let mut vm = Vm::new();
//!     let value = vm.eval("var result = 123\n")?;
//!
//!     assert_eq!(value.type_name(), "integer");
//!     assert_eq!(value.as_i64(), 123);
//!     Ok(())
//! }
//! ```
//!
//! # The `result` binding
//!
//! A successful evaluation returns the program's top-level `result` binding.
//! If the program does not define `result`, it still succeeds and returns
//! `nothing`:
//!
//! ```
//! # use fidan_embed::{EmbedError, Vm};
//! # fn main() -> Result<(), EmbedError> {
//! let mut vm = Vm::new();
//! let value = vm.eval("var answer = 42\n")?;
//!
//! assert!(value.is_nothing());
//! assert_eq!(value.type_name(), "nothing");
//! # Ok(())
//! # }
//! ```
//!
//! # Handling errors
//!
//! Parse, type and runtime failures are returned as
//! [`EmbedError::Message`] carrying the diagnostic text from `libfidan`:
//!
//! ```
//! use fidan_embed::{EmbedError, Vm};
//!
//! let mut vm = Vm::new();
//! match vm.eval("var result =\n") {
//!     Ok(value) => panic!("expected a parse error, got {}", value.as_display_string()),
//!     Err(EmbedError::Message(message)) => assert!(!message.is_empty()),
//!     Err(other) => panic!("unexpected error: {other}"),
//! }
//! ```
//!
//! # Ownership
//!
//! - [`Vm`] owns its `libfidan` VM handle and frees it when dropped.
//! - Every [`Value`] owns its own `libfidan` value handle and frees it when
//!   dropped. A `Value` does not borrow from the `Vm` that produced it.
//!   [`Value::clone`] asks `libfidan` for a separate handle.
//! - Each call to [`Vm::eval`] or [`Vm::eval_file`] compiles and runs its
//!   source as a separate program. Do not rely on bindings from one call being
//!   visible in the next.
//!
//! ```
//! # use fidan_embed::{EmbedError, Vm};
//! # fn main() -> Result<(), EmbedError> {
//! let mut vm = Vm::new();
//! let value = vm.eval("var shared = 1\nvar result = shared + 1\n")?;
//!
//! // `shared` was defined by the previous call only.
//! assert!(vm.eval("var result = shared\n").is_err());
//!
//! // The value stays valid after the VM is dropped.
//! drop(vm);
//! assert_eq!(value.as_i64(), 2);
//! # Ok(())
//! # }
//! ```
//!
//! This crate makes no thread-safety or sandboxing guarantees. `Vm` and
//! `Value` are neither `Send` nor `Sync`, so they stay on the thread that
//! created them.

use libfidan::{
    FidanValue, FidanVm, fidan_eval, fidan_eval_file, fidan_value_as_bool, fidan_value_as_float,
    fidan_value_as_int, fidan_value_clone, fidan_value_free, fidan_value_is_nothing,
    fidan_value_string_bytes, fidan_value_string_len, fidan_value_to_string, fidan_value_type_name,
    fidan_vm_free, fidan_vm_last_error, fidan_vm_new, fidan_vm_set_base_dir,
};
use std::ffi::{CStr, CString};
use std::path::Path;
use std::ptr::NonNull;
use thiserror::Error;

/// Error returned by [`Vm`] operations.
#[derive(Debug, Error)]
pub enum EmbedError {
    /// `libfidan` reported a failure, such as a parse, type or runtime error.
    /// The string is the diagnostic message recorded by the VM.
    #[error("{0}")]
    Message(String),
    /// A path passed to [`Vm::set_base_dir`] or [`Vm::eval_file`] contained
    /// a NUL byte and cannot be passed to the C ABI.
    #[error("string contains interior NUL byte")]
    InteriorNul,
}

/// A Fidan virtual machine handle.
///
/// See the [crate-level documentation](crate) for ownership details.
pub struct Vm {
    raw: NonNull<FidanVm>,
}

impl Vm {
    /// Creates a new VM.
    ///
    /// The base directory used by [`Vm::eval`] to resolve imports starts as
    /// the process's current working directory.
    ///
    /// ```
    /// use fidan_embed::Vm;
    ///
    /// let vm = Vm::new();
    /// # drop(vm);
    /// ```
    pub fn new() -> Self {
        let raw = NonNull::new(fidan_vm_new()).expect("fidan_vm_new returned null");
        Self { raw }
    }

    /// Sets the directory that [`Vm::eval`] uses to resolve relative `use`
    /// imports in in-memory source.
    ///
    /// The path is stored as given; it is not checked for existence here.
    /// [`Vm::eval_file`] does not use this setting: it resolves imports
    /// relative to the evaluated file.
    ///
    /// # Errors
    ///
    /// Returns [`EmbedError::InteriorNul`] if the path contains a NUL byte.
    ///
    /// ```
    /// use fidan_embed::{EmbedError, Vm};
    /// use std::fs;
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = std::env::temp_dir().join(format!("fidan-embed-doc-base-{}", std::process::id()));
    /// fs::create_dir_all(&dir)?;
    /// fs::write(
    ///     dir.join("helper.fdn"),
    ///     "action greet returns string {\n    return \"hi\"\n}\n",
    /// )?;
    ///
    /// let mut vm = Vm::new();
    /// vm.set_base_dir(&dir)?;
    /// let value = vm.eval("use helper\nvar result = helper.greet()\n")?;
    /// assert_eq!(value.as_string().as_deref(), Some("hi"));
    ///
    /// assert!(matches!(vm.set_base_dir("bad\0path"), Err(EmbedError::InteriorNul)));
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn set_base_dir(&mut self, path: impl AsRef<Path>) -> Result<(), EmbedError> {
        let owned = path.as_ref().to_string_lossy().into_owned();
        let c_path = CString::new(owned).map_err(|_| EmbedError::InteriorNul)?;
        let ok = unsafe { fidan_vm_set_base_dir(self.raw.as_ptr(), c_path.as_ptr()) };
        if ok == 1 {
            Ok(())
        } else {
            Err(self.take_last_error())
        }
    }

    /// Compiles and runs `source`, returning its top-level `result` binding,
    /// or `nothing` if the program does not define one.
    ///
    /// # Errors
    ///
    /// Returns [`EmbedError::Message`] if the source fails to compile or run.
    ///
    /// ```
    /// use fidan_embed::{EmbedError, Vm};
    ///
    /// # fn main() -> Result<(), EmbedError> {
    /// let mut vm = Vm::new();
    /// let value = vm.eval("var result = \"hello\"\n")?;
    /// assert_eq!(value.as_string().as_deref(), Some("hello"));
    ///
    /// assert!(matches!(vm.eval("var result =\n"), Err(EmbedError::Message(_))));
    /// # Ok(())
    /// # }
    /// ```
    pub fn eval(&mut self, source: &str) -> Result<Value, EmbedError> {
        let raw = unsafe { fidan_eval(self.raw.as_ptr(), source.as_ptr(), source.len()) };
        self.wrap_result(raw)
    }

    /// Compiles and runs the Fidan file at `path`, returning its top-level
    /// `result` binding, or `nothing` if the program does not define one.
    ///
    /// Relative `use` imports are resolved from the file's location; the
    /// directory set with [`Vm::set_base_dir`] is not used.
    ///
    /// # Errors
    ///
    /// Returns [`EmbedError::InteriorNul`] if the path contains a NUL byte,
    /// or [`EmbedError::Message`] if the file cannot be read, compiled or run.
    ///
    /// ```
    /// use fidan_embed::{EmbedError, Vm};
    /// use std::fs;
    ///
    /// # fn main() -> Result<(), Box<dyn std::error::Error>> {
    /// let dir = std::env::temp_dir().join(format!("fidan-embed-doc-file-{}", std::process::id()));
    /// fs::create_dir_all(&dir)?;
    /// let script = dir.join("main.fdn");
    /// fs::write(&script, "var result = 2 + 3\n")?;
    ///
    /// let mut vm = Vm::new();
    /// let value = vm.eval_file(&script)?;
    /// assert_eq!(value.as_i64(), 5);
    ///
    /// let missing = vm.eval_file(dir.join("missing.fdn"));
    /// assert!(matches!(missing, Err(EmbedError::Message(_))));
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok(())
    /// # }
    /// ```
    pub fn eval_file(&mut self, path: impl AsRef<Path>) -> Result<Value, EmbedError> {
        let owned = path.as_ref().to_string_lossy().into_owned();
        let c_path = CString::new(owned).map_err(|_| EmbedError::InteriorNul)?;
        let raw = unsafe { fidan_eval_file(self.raw.as_ptr(), c_path.as_ptr()) };
        self.wrap_result(raw)
    }

    fn wrap_result(&mut self, raw: *mut FidanValue) -> Result<Value, EmbedError> {
        match NonNull::new(raw) {
            Some(raw) => Ok(Value { raw }),
            None => Err(self.take_last_error()),
        }
    }

    fn take_last_error(&self) -> EmbedError {
        let raw = unsafe { fidan_vm_last_error(self.raw.as_ptr()) };
        if raw.is_null() {
            EmbedError::Message("unknown libfidan error".to_string())
        } else {
            let msg = unsafe { CStr::from_ptr(raw) }
                .to_string_lossy()
                .into_owned();
            EmbedError::Message(msg)
        }
    }
}

impl Default for Vm {
    fn default() -> Self {
        Self::new()
    }
}

impl Drop for Vm {
    fn drop(&mut self) {
        unsafe {
            fidan_vm_free(self.raw.as_ptr());
        }
    }
}

/// A value returned by [`Vm::eval`] or [`Vm::eval_file`].
///
/// The accessors do not fail: when the value has a different type they
/// return a fallback (`0`, `0.0`, `false` or `None`). Check
/// [`Value::type_name`] first when the type is not known in advance.
///
/// ```
/// use fidan_embed::{EmbedError, Vm};
///
/// # fn main() -> Result<(), EmbedError> {
/// let mut vm = Vm::new();
/// let value = vm.eval("var result = \"text\"\n")?;
///
/// assert_eq!(value.type_name(), "string");
/// assert_eq!(value.as_string().as_deref(), Some("text"));
/// assert_eq!(value.as_i64(), 0); // fallback for a non-numeric value
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct Value {
    raw: NonNull<FidanValue>,
}

impl Value {
    /// Returns the Fidan type name of the value, such as `"integer"`,
    /// `"string"` or `"nothing"`.
    pub fn type_name(&self) -> String {
        let raw = unsafe { fidan_value_type_name(self.raw.as_ptr()) };
        let value = Value {
            raw: NonNull::new(raw).expect("type_name returned null"),
        };
        value.as_display_string()
    }

    /// Formats the value the way Fidan displays it, for any type.
    pub fn as_display_string(&self) -> String {
        let raw = unsafe { fidan_value_to_string(self.raw.as_ptr()) };
        let value = Value {
            raw: NonNull::new(raw).expect("to_string returned null"),
        };
        value.as_string().unwrap_or_default()
    }

    /// Returns an integer as `i64`. A float is truncated toward zero, a
    /// boolean becomes `0` or `1`, and any other type returns `0`.
    pub fn as_i64(&self) -> i64 {
        unsafe { fidan_value_as_int(self.raw.as_ptr()) }
    }

    /// Returns a float as `f64`. An integer is converted, and any other type
    /// returns `0.0`.
    pub fn as_f64(&self) -> f64 {
        unsafe { fidan_value_as_float(self.raw.as_ptr()) }
    }

    /// Returns a boolean. A non-zero integer is `true`, and any other type
    /// returns `false`.
    pub fn as_bool(&self) -> bool {
        unsafe { fidan_value_as_bool(self.raw.as_ptr()) != 0 }
    }

    /// Returns `true` if the value is `nothing`.
    pub fn is_nothing(&self) -> bool {
        unsafe { fidan_value_is_nothing(self.raw.as_ptr()) != 0 }
    }

    /// Returns the contents of a string value, or `None` for any other type.
    ///
    /// Use [`Value::as_display_string`] to format a value of any type.
    pub fn as_string(&self) -> Option<String> {
        let len = unsafe { fidan_value_string_len(self.raw.as_ptr()) };
        let bytes = unsafe { fidan_value_string_bytes(self.raw.as_ptr()) };
        if bytes.is_null() {
            return None;
        }
        let slice = unsafe { std::slice::from_raw_parts(bytes, len) };
        Some(String::from_utf8_lossy(slice).into_owned())
    }
}

impl Clone for Value {
    fn clone(&self) -> Self {
        let raw = unsafe { fidan_value_clone(self.raw.as_ptr()) };
        Self {
            raw: NonNull::new(raw).expect("clone returned null"),
        }
    }
}

impl Drop for Value {
    fn drop(&mut self) {
        unsafe {
            fidan_value_free(self.raw.as_ptr());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_dir() -> std::path::PathBuf {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .expect("clock before unix epoch")
            .as_nanos();
        let dir = std::env::temp_dir().join(format!("fidan-embed-test-{unique}"));
        fs::create_dir_all(&dir).expect("create temp test dir");
        dir
    }

    #[test]
    fn safe_wrapper_eval_returns_result() {
        let mut vm = Vm::new();
        let value = vm.eval("var result = 123\n").expect("eval ok");
        assert_eq!(value.as_i64(), 123);
        assert_eq!(value.type_name(), "integer");
    }

    #[test]
    fn safe_wrapper_eval_file_resolves_relative_imports() {
        let dir = temp_dir();
        fs::write(
            dir.join("helper.fdn"),
            "action greet returns string {\n    return \"hi\"\n}\n",
        )
        .expect("write helper");
        fs::write(
            dir.join("main.fdn"),
            "use helper\nvar result = helper.greet()\n",
        )
        .expect("write main");

        let mut vm = Vm::new();
        let value = vm.eval_file(dir.join("main.fdn")).expect("eval file ok");
        assert_eq!(value.as_display_string(), "hi");

        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn safe_wrapper_surfaces_errors() {
        let mut vm = Vm::new();
        let err = vm
            .eval("var result =\n")
            .expect_err("expected parse failure");
        let text = err.to_string();
        assert!(!text.is_empty());
    }
}
