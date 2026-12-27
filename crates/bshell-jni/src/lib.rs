//! Hand written JNI plumbing, shared by the Android client and the Android
//! execution end.
//!
//! Why hand written: this project has no access to crates.io, so there is no
//! `jni` crate. The `JNINativeInterface` layout is fixed by the JNI
//! specification, and every index used below was produced by a C oracle that
//! includes the real `jni.h`:
//!
//! ```text
//!   .tools/jni-oracle/jni-oracle.c        (compiled with w64devkit gcc + JDK jni.h)
//!   .tools/jni-oracle/jni-oracle.exe      (prints the indices)
//! ```
//!
//! The calling convention is `extern "system"`, which is exactly `JNICALL`:
//! `__stdcall` on 32-bit Windows and the plain C convention everywhere else.
//! That also lets this module compile for the host, where
//! `tools/jni-host-test/` loads a cdylib into a desktop JVM and exercises every
//! function that touches the table — the only way to verify the indices without
//! a phone.
//!
//! The surface is deliberately tiny: the Kotlin side owns the sockets and only
//! ever calls functions that pass integers and byte arrays, so there is no
//! callback machinery and no string marshalling beyond the arguments.

use std::ffi::{c_char, c_void, CStr, CString};

// ---------------------------------------------------------------------------
// JNI primitive types
// ---------------------------------------------------------------------------

pub type JBoolean = u8;
pub type JByte = i8;
pub type JInt = i32;
pub type JLong = i64;
pub type JObject = *mut c_void;
pub type JClass = *mut c_void;
pub type JString = *mut c_void;
pub type JByteArray = *mut c_void;
pub type JThrowable = *mut c_void;
pub type JNIEnvPtr = *mut JniEnv;

/// `JNIEnv` is a pointer to a pointer to the function table.
///
/// Public because it appears in the signature of the exported native methods.
#[repr(C)]
pub struct JniEnv {
    functions: *const *const c_void,
}

/// `JNI_ABORT`: free the buffer without copying changes back.
pub const JNI_ABORT: JInt = 2;

// ---------------------------------------------------------------------------
// function table indices (produced by .tools/jni-oracle)
// ---------------------------------------------------------------------------

pub mod jni_abi {
    //! `JNINativeInterface` slot numbers, verified against the real `jni.h`.
    //!
    //! Do not edit these by hand: regenerate with `.tools/jni-oracle` and the
    //! host test will tell you if a slot is wrong.

    /// Number of function pointers in `JNINativeInterface` (JDK 21).
    pub const FUNCTION_TABLE_LEN: usize = 233;

    pub const FIND_CLASS: usize = 6;
    pub const THROW_NEW: usize = 14;
    pub const EXCEPTION_OCCURRED: usize = 15;
    pub const EXCEPTION_CLEAR: usize = 17;
    pub const DELETE_LOCAL_REF: usize = 23;
    pub const NEW_STRING_UTF: usize = 167;
    pub const GET_STRING_UTF_CHARS: usize = 169;
    pub const RELEASE_STRING_UTF_CHARS: usize = 170;
    pub const GET_ARRAY_LENGTH: usize = 171;
    pub const NEW_BYTE_ARRAY: usize = 176;
    pub const GET_BYTE_ARRAY_ELEMENTS: usize = 184;
    pub const RELEASE_BYTE_ARRAY_ELEMENTS: usize = 192;
    pub const SET_BYTE_ARRAY_REGION: usize = 208;
}

use jni_abi::{
    DELETE_LOCAL_REF as IDX_DELETE_LOCAL_REF, EXCEPTION_CLEAR as IDX_EXCEPTION_CLEAR,
    EXCEPTION_OCCURRED as IDX_EXCEPTION_OCCURRED, FIND_CLASS as IDX_FIND_CLASS,
    FUNCTION_TABLE_LEN, GET_ARRAY_LENGTH as IDX_GET_ARRAY_LENGTH,
    GET_BYTE_ARRAY_ELEMENTS as IDX_GET_BYTE_ARRAY_ELEMENTS,
    GET_STRING_UTF_CHARS as IDX_GET_STRING_UTF_CHARS, NEW_BYTE_ARRAY as IDX_NEW_BYTE_ARRAY,
    NEW_STRING_UTF as IDX_NEW_STRING_UTF,
    RELEASE_BYTE_ARRAY_ELEMENTS as IDX_RELEASE_BYTE_ARRAY_ELEMENTS,
    RELEASE_STRING_UTF_CHARS as IDX_RELEASE_STRING_UTF_CHARS,
    SET_BYTE_ARRAY_REGION as IDX_SET_BYTE_ARRAY_REGION, THROW_NEW as IDX_THROW_NEW,
};

/// Fetch one entry out of the `JNIEnv` function table.
#[inline]
pub unsafe fn slot(env: JNIEnvPtr, index: usize) -> *const c_void {
    debug_assert!(index < FUNCTION_TABLE_LEN);
    *(*env).functions.add(index)
}

/// Declare a typed wrapper around one function-table slot.
#[macro_export]
macro_rules! jni_fn {
    ($name:ident, $index:expr, ($($arg:ident: $ty:ty),*) -> $ret:ty) => {
        #[inline]
        unsafe fn $name(env: $crate::JNIEnvPtr $(, $arg: $ty)*) -> $ret {
            let f: unsafe extern "system" fn($crate::JNIEnvPtr $(, $ty)*) -> $ret =
                std::mem::transmute($crate::slot(env, $index));
            f(env $(, $arg)*)
        }
    };
}

jni_fn!(find_class, IDX_FIND_CLASS, (name: *const c_char) -> JClass);
jni_fn!(throw_new, IDX_THROW_NEW, (class: JClass, message: *const c_char) -> JInt);
jni_fn!(exception_occurred, IDX_EXCEPTION_OCCURRED, () -> JThrowable);
jni_fn!(exception_clear, IDX_EXCEPTION_CLEAR, () -> ());
jni_fn!(delete_local_ref, IDX_DELETE_LOCAL_REF, (object: JObject) -> ());
jni_fn!(new_string_utf, IDX_NEW_STRING_UTF, (chars: *const c_char) -> JString);
jni_fn!(
    get_string_utf_chars,
    IDX_GET_STRING_UTF_CHARS,
    (string: JString, is_copy: *mut JBoolean) -> *const c_char
);
jni_fn!(
    release_string_utf_chars,
    IDX_RELEASE_STRING_UTF_CHARS,
    (string: JString, chars: *const c_char) -> ()
);
jni_fn!(get_array_length, IDX_GET_ARRAY_LENGTH, (array: JByteArray) -> JInt);
jni_fn!(new_byte_array, IDX_NEW_BYTE_ARRAY, (length: JInt) -> JByteArray);
jni_fn!(
    get_byte_array_elements,
    IDX_GET_BYTE_ARRAY_ELEMENTS,
    (array: JByteArray, is_copy: *mut JBoolean) -> *mut JByte
);
jni_fn!(
    release_byte_array_elements,
    IDX_RELEASE_BYTE_ARRAY_ELEMENTS,
    (array: JByteArray, elements: *mut JByte, mode: JInt) -> ()
);
jni_fn!(
    set_byte_array_region,
    IDX_SET_BYTE_ARRAY_REGION,
    (array: JByteArray, start: JInt, len: JInt, buf: *const JByte) -> ()
);

// ---------------------------------------------------------------------------
// helpers
// ---------------------------------------------------------------------------

/// Throw a Java exception, clearing any pending one first.
pub unsafe fn throw(env: JNIEnvPtr, class: &str, message: &str) {
    if !exception_occurred(env).is_null() {
        // Never throw on top of a pending exception.
        exception_clear(env);
    }
    let Ok(name) = CString::new(class) else { return };
    let payload =
        CString::new(message).unwrap_or_else(|_| CString::new("error").unwrap_or_default());
    let clazz = find_class(env, name.as_ptr());
    if clazz.is_null() {
        exception_clear(env);
        return;
    }
    throw_new(env, clazz, payload.as_ptr());
    delete_local_ref(env, clazz);
}

/// Read a Java `String` into a Rust `String`. A null argument becomes `""`.
pub unsafe fn read_string(env: JNIEnvPtr, string: JString) -> String {
    if string.is_null() {
        return String::new();
    }
    let chars = get_string_utf_chars(env, string, std::ptr::null_mut());
    if chars.is_null() {
        return String::new();
    }
    let owned = CStr::from_ptr(chars).to_string_lossy().into_owned();
    release_string_utf_chars(env, string, chars);
    owned
}

/// Copy a Java `byte[]` into a `Vec<u8>`.
pub unsafe fn read_bytes(env: JNIEnvPtr, array: JByteArray) -> Vec<u8> {
    if array.is_null() {
        return Vec::new();
    }
    let len = get_array_length(env, array);
    if len <= 0 {
        return Vec::new();
    }
    let elements = get_byte_array_elements(env, array, std::ptr::null_mut());
    if elements.is_null() {
        return Vec::new();
    }
    let owned = std::slice::from_raw_parts(elements as *const u8, len as usize).to_vec();
    release_byte_array_elements(env, array, elements, JNI_ABORT);
    owned
}

/// Build a Java `byte[]` from a slice.
pub unsafe fn write_bytes(env: JNIEnvPtr, data: &[u8]) -> JByteArray {
    let array = new_byte_array(env, data.len() as JInt);
    if array.is_null() {
        return array;
    }
    if !data.is_empty() {
        set_byte_array_region(env, array, 0, data.len() as JInt, data.as_ptr() as *const JByte);
    }
    array
}

/// Build a Java `String` from a Rust `&str`.
pub unsafe fn write_string(env: JNIEnvPtr, data: &str) -> JString {
    let Ok(text) = CString::new(data) else {
        return std::ptr::null_mut();
    };
    new_string_utf(env, text.as_ptr())
}

#[cfg(test)]
mod tests {
    use super::jni_abi::*;

    #[test]
    fn the_table_indices_are_within_bounds_and_ordered() {
        // These are the slots the JDK 21 jni.h produced. Ordering matters: a
        // transposed pair would still be "in bounds" but would call the wrong
        // function, and the host test would catch it only at call time.
        assert_eq!(FUNCTION_TABLE_LEN, 233);
        for (name, index) in [
            ("FindClass", FIND_CLASS),
            ("ThrowNew", THROW_NEW),
            ("ExceptionOccurred", EXCEPTION_OCCURRED),
            ("ExceptionClear", EXCEPTION_CLEAR),
            ("DeleteLocalRef", DELETE_LOCAL_REF),
            ("NewStringUTF", NEW_STRING_UTF),
            ("GetStringUTFChars", GET_STRING_UTF_CHARS),
            ("ReleaseStringUTFChars", RELEASE_STRING_UTF_CHARS),
            ("GetArrayLength", GET_ARRAY_LENGTH),
            ("NewByteArray", NEW_BYTE_ARRAY),
            ("GetByteArrayElements", GET_BYTE_ARRAY_ELEMENTS),
            ("ReleaseByteArrayElements", RELEASE_BYTE_ARRAY_ELEMENTS),
            ("SetByteArrayRegion", SET_BYTE_ARRAY_REGION),
        ] {
            assert!(index < FUNCTION_TABLE_LEN, "{name} is out of bounds");
        }

        assert!(FIND_CLASS < THROW_NEW);
        assert!(THROW_NEW < EXCEPTION_OCCURRED);
        assert!(EXCEPTION_OCCURRED < EXCEPTION_CLEAR);
        assert!(EXCEPTION_CLEAR < DELETE_LOCAL_REF);
        assert!(NEW_STRING_UTF < GET_STRING_UTF_CHARS);
        assert!(GET_STRING_UTF_CHARS < RELEASE_STRING_UTF_CHARS);
        assert!(RELEASE_STRING_UTF_CHARS < GET_ARRAY_LENGTH);
        assert!(GET_ARRAY_LENGTH < NEW_BYTE_ARRAY);
        assert!(NEW_BYTE_ARRAY < GET_BYTE_ARRAY_ELEMENTS);
        assert!(GET_BYTE_ARRAY_ELEMENTS < RELEASE_BYTE_ARRAY_ELEMENTS);
        assert!(RELEASE_BYTE_ARRAY_ELEMENTS < SET_BYTE_ARRAY_REGION);
    }
}
