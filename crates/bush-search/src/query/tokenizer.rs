//! Use bundled SQLite's actual Unicode 6.1 token boundaries and folding.

use std::{
    ffi::{c_char, c_void},
    io,
    marker::PhantomData,
    ptr, slice,
};

use rusqlite::{Connection, ffi, types::ToSqlOutput};

use crate::Result;

pub(super) struct Tokenizer<'a> {
    tokenizer: *mut ffi::Fts5Tokenizer,
    tokenize: ffi::fts5_tokenizer,
    connection: PhantomData<&'a Connection>,
}

impl<'a> Tokenizer<'a> {
    pub(super) fn new(conn: &'a Connection) -> Result<Self> {
        let mut api: *mut ffi::fts5_api = ptr::null_mut();
        let binding = ToSqlOutput::Pointer(((&raw mut api).cast(), c"fts5_api_ptr", None));
        conn.query_row("SELECT fts5(?1)", [binding], |_| Ok(()))?;
        if api.is_null() {
            return Err(io::Error::other("SQLite FTS5 API unavailable").into());
        }

        let mut tokenizer = ptr::null_mut();
        // SAFETY: SQLite supplied its connection-owned FTS5 API. All output
        // pointers point to live locals, and the tokenizer takes zero options.
        let tokenize = unsafe {
            let mut methods: ffi::fts5_tokenizer = std::mem::zeroed();
            let mut context = ptr::null_mut();
            sqlite_ok((*api).xFindTokenizer.expect("bundled FTS5 API")(
                api,
                c"unicode61".as_ptr(),
                &mut context,
                &mut methods,
            ))?;
            sqlite_ok(methods.xCreate.expect("bundled unicode61 tokenizer")(
                context,
                ptr::null_mut(),
                0,
                &mut tokenizer,
            ))?;
            methods
        };
        Ok(Self {
            tokenizer,
            tokenize,
            connection: PhantomData,
        })
    }

    pub(super) fn terms(&self, input: &str) -> Result<Vec<String>> {
        let mut terms = Vec::<String>::new();
        // SAFETY: The tokenizer is alive, input and the callback context
        // remain valid for the duration of this synchronous call.
        sqlite_ok(unsafe {
            self.tokenize
                .xTokenize
                .expect("bundled unicode61 tokenizer")(
                self.tokenizer,
                (&raw mut terms).cast(),
                ffi::FTS5_TOKENIZE_QUERY,
                input.as_ptr().cast(),
                i32::try_from(input.len())?,
                Some(collect_token),
            )
        })?;
        Ok(terms)
    }
}

impl Drop for Tokenizer<'_> {
    fn drop(&mut self) {
        // SAFETY: This struct uniquely owns the tokenizer instance.
        unsafe { self.tokenize.xDelete.expect("bundled unicode61 tokenizer")(self.tokenizer) };
    }
}

unsafe extern "C" fn collect_token(
    context: *mut c_void,
    _: i32,
    token: *const c_char,
    len: i32,
    _: i32,
    _: i32,
) -> i32 {
    if len <= 0 || token.is_null() {
        return ffi::SQLITE_ERROR;
    }
    // SAFETY: FTS5 supplies the token bytes for this callback. The context
    // points to the caller's Vec<String>.
    let bytes = unsafe { slice::from_raw_parts(token.cast::<u8>(), len as usize) };
    let Ok(text) = std::str::from_utf8(bytes) else {
        return ffi::SQLITE_ERROR;
    };
    // SAFETY: xTokenize invokes the callback synchronously with the supplied Vec.
    unsafe { &mut *context.cast::<Vec<String>>() }.push(text.to_owned());
    ffi::SQLITE_OK
}

fn sqlite_ok(code: i32) -> rusqlite::Result<()> {
    if code == ffi::SQLITE_OK {
        Ok(())
    } else {
        Err(rusqlite::Error::SqliteFailure(ffi::Error::new(code), None))
    }
}
