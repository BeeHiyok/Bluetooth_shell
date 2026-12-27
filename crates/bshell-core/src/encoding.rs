//! Output transcoding from the child's code page to UTF-8.
//!
//! Why this exists: `cmd.exe` writes its output using the *console* output code
//! page. When the server spawns children with `CREATE_NO_WINDOW` (to avoid a
//! console window flashing for every command) there is no usable console, so
//! `chcp 65001` silently does nothing and a Chinese Windows emits GBK bytes
//! (`c4 e3 ba c3 ...` for 浣犲ソ). Measured on Windows 11, see the encoding tests.
//!
//! Rather than depend on the child's console state, the server decodes the pipe
//! bytes itself:
//!
//! * [`Encoding::Auto`] (default) 鈥?if the chunk is valid UTF-8 it is forwarded
//!   untouched, otherwise it is decoded with the fallback code page (the system
//!   OEM code page by default) and re-encoded as UTF-8. This handles PowerShell
//!   (UTF-8, thanks to its own `OutputEncoding` preamble) and cmd (GBK) at the
//!   same time.
//! * [`Encoding::Keep`] 鈥?raw passthrough, for binary transfers.
//! * [`Encoding::Oem`] / [`Encoding::Ansi`] / [`Encoding::CodePage`] 鈥?always
//!   decode from that code page.
//!
//! The decoder is streaming: a multi-byte character split across two pipe reads
//! is held back and completed on the next chunk.

/// How the server interprets the bytes coming out of a child process.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Encoding {
    /// Never touch the bytes. The client receives exactly what the program
    /// wrote, so binary output survives.
    Keep,
    /// Assume UTF-8 and forward as is.
    Utf8,
    /// Forward valid UTF-8, transcode everything else from the fallback code
    /// page.
    Auto,
    /// Always decode from the system OEM code page (the console code page).
    Oem,
    /// Always decode from the system ANSI code page (the "A" Win32 APIs).
    Ansi,
    /// Always decode from an explicit code page number, e.g. 936 for GBK.
    CodePage(u32),
}

/// Windows code page identifiers used by the well known aliases.
pub const CP_UTF8: u32 = 65001;
pub const CP_GBK: u32 = 936;
pub const CP_BIG5: u32 = 950;
pub const CP_SHIFT_JIS: u32 = 932;
pub const CP_EUC_KR: u32 = 949;

/// Sentinel meaning "ask the OS for the OEM code page".
const CP_OEM_SENTINEL: u32 = 0;
/// Sentinel meaning "ask the OS for the ANSI code page".
const CP_ANSI_SENTINEL: u32 = 1;

impl Encoding {
    pub fn from_name(s: &str) -> Option<Encoding> {
        let lower = s.trim().to_ascii_lowercase();
        Some(match lower.as_str() {
            "keep" | "raw" | "none" | "binary" => Encoding::Keep,
            "utf8" | "utf-8" => Encoding::Utf8,
            "auto" => Encoding::Auto,
            "oem" => Encoding::Oem,
            "ansi" | "acp" => Encoding::Ansi,
            "gbk" | "gb2312" | "gb18030" | "cp936" => Encoding::CodePage(CP_GBK),
            "big5" | "cp950" => Encoding::CodePage(CP_BIG5),
            "sjis" | "shift_jis" | "shift-jis" | "cp932" => Encoding::CodePage(CP_SHIFT_JIS),
            "euc-kr" | "euckr" | "cp949" => Encoding::CodePage(CP_EUC_KR),
            other => {
                let digits = other.strip_prefix("cp").unwrap_or(other);
                let code: u32 = digits.parse().ok()?;
                if code == 0 || code > 65535 {
                    return None;
                }
                Encoding::CodePage(code)
            }
        })
    }

    pub fn name(self) -> String {
        match self {
            Encoding::Keep => "keep".to_string(),
            Encoding::Utf8 => "utf8".to_string(),
            Encoding::Auto => "auto".to_string(),
            Encoding::Oem => "oem".to_string(),
            Encoding::Ansi => "ansi".to_string(),
            Encoding::CodePage(cp) => format!("cp{cp}"),
        }
    }

    /// Code page used to decode bytes that are not valid UTF-8.
    pub fn fallback_code_page(self) -> u32 {
        match self {
            Encoding::Oem => CP_OEM_SENTINEL,
            Encoding::Ansi => CP_ANSI_SENTINEL,
            // `Auto` falls back to the OEM code page: that is what a console
            // application writes to a redirected handle.
            Encoding::Auto | Encoding::Keep | Encoding::Utf8 => CP_OEM_SENTINEL,
            Encoding::CodePage(cp) => cp,
        }
    }

    fn is_passthrough(self) -> bool {
        matches!(self, Encoding::Keep | Encoding::Utf8)
    }
}

/// Largest run of trailing bytes we will hold while waiting for the rest of a
/// character. Beyond this the data cannot be a single split character.
const MAX_HELD_BYTES: usize = 4;

/// Streaming decoder for one pipe.
pub struct StreamDecoder {
    encoding: Encoding,
    pending: Vec<u8>,
}

impl StreamDecoder {
    pub fn new(encoding: Encoding) -> Self {
        StreamDecoder {
            encoding,
            pending: Vec::new(),
        }
    }

    pub fn encoding(&self) -> Encoding {
        self.encoding
    }

    /// Feed one chunk, get back zero or more UTF-8 bytes that are ready to send.
    pub fn push(&mut self, chunk: &[u8]) -> Vec<u8> {
        if chunk.is_empty() {
            return Vec::new();
        }
        if self.encoding.is_passthrough() {
            return chunk.to_vec();
        }
        self.pending.extend_from_slice(chunk);
        match self.encoding {
            Encoding::Auto => self.drain_auto(),
            Encoding::Keep | Encoding::Utf8 => unreachable!(),
            other => self.drain_code_page(other.fallback_code_page()),
        }
    }

    /// Emit whatever is still buffered. Call once the pipe reaches EOF.
    pub fn flush(&mut self) -> Vec<u8> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let data = std::mem::take(&mut self.pending);
        match self.encoding {
            Encoding::Keep | Encoding::Utf8 => data,
            Encoding::Auto => {
                if std::str::from_utf8(&data).is_ok() {
                    data
                } else {
                    decode_code_page(&data, Encoding::Auto.fallback_code_page())
                }
            }
            other => decode_code_page(&data, other.fallback_code_page()),
        }
    }

    /// Forward as much valid UTF-8 as possible; transcode as soon as we know
    /// the stream is not UTF-8.
    fn drain_auto(&mut self) -> Vec<u8> {
        match std::str::from_utf8(&self.pending) {
            Ok(_) => std::mem::take(&mut self.pending),
            Err(e) => {
                let incomplete_tail = e.error_len().is_none();
                if incomplete_tail && self.pending.len() <= MAX_HELD_BYTES {
                    // Could still become valid UTF-8 once the rest arrives.
                    let valid = e.valid_up_to();
                    let ready = self.pending[..valid].to_vec();
                    self.pending.drain(..valid);
                    ready
                } else if incomplete_tail {
                    // Too long to be a split character: not UTF-8.
                    let data = std::mem::take(&mut self.pending);
                    decode_code_page(&data, Encoding::Auto.fallback_code_page())
                } else {
                    // A definite encoding error early in the buffer: treat the
                    // whole buffer as the fallback code page.
                    let data = std::mem::take(&mut self.pending);
                    decode_code_page(&data, Encoding::Auto.fallback_code_page())
                }
            }
        }
    }

    /// Decode a whole chunk from a known code page, holding back a trailing
    /// lead byte whose trail byte has not arrived yet.
    fn drain_code_page(&mut self, code_page: u32) -> Vec<u8> {
        let split = if is_dbcs(code_page) {
            dbcs_complete_prefix(&self.pending)
        } else {
            self.pending.len()
        };
        if split == 0 {
            return Vec::new();
        }
        let ready: Vec<u8> = self.pending[..split].to_vec();
        self.pending.drain(..split);
        decode_code_page(&ready, code_page)
    }
}

/// Length of the longest prefix of `buf` that ends on a character boundary of a
/// double byte character set.
///
/// Inside a DBCS every byte >= 0x80 starts a two byte character, so a trailing
/// lone high byte is an incomplete character and must wait for the next chunk.
fn dbcs_complete_prefix(buf: &[u8]) -> usize {
    let mut i = 0;
    let mut complete = 0;
    while i < buf.len() {
        if buf[i] < 0x80 {
            i += 1;
            complete = i;
        } else if i + 1 < buf.len() {
            i += 2;
            complete = i;
        } else {
            break;
        }
    }
    complete
}

/// Double byte character sets where a trailing byte >= 0x80 may be a lead byte.
fn is_dbcs(code_page: u32) -> bool {
    matches!(
        resolve_code_page(code_page),
        CP_SHIFT_JIS | CP_GBK | CP_EUC_KR | CP_BIG5 | 1361
    )
}

fn resolve_code_page(code_page: u32) -> u32 {
    match code_page {
        CP_ANSI_SENTINEL => system_code_page(false),
        CP_OEM_SENTINEL => system_code_page(true),
        other => other,
    }
}

pub fn system_code_page(oem: bool) -> u32 {
    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn GetOEMCP() -> u32;
            fn GetACP() -> u32;
        }
        unsafe {
            if oem {
                GetOEMCP()
            } else {
                GetACP()
            }
        }
    }
    #[cfg(not(windows))]
    {
        let _ = oem;
        CP_UTF8
    }
}

/// Decode `bytes` from `code_page` and return UTF-8.
///
/// On non-Windows hosts the platform conversion is unavailable, so the bytes
/// are returned unchanged.
pub fn decode_code_page(bytes: &[u8], code_page: u32) -> Vec<u8> {
    if bytes.is_empty() {
        return Vec::new();
    }
    let code_page = resolve_code_page(code_page);
    if code_page == CP_UTF8 {
        return bytes.to_vec();
    }

    #[cfg(windows)]
    {
        #[link(name = "kernel32")]
        unsafe extern "system" {
            fn MultiByteToWideChar(
                code_page: u32,
                flags: u32,
                multi_byte: *const u8,
                multi_byte_len: i32,
                wide_char: *mut u16,
                wide_char_len: i32,
            ) -> i32;
            fn WideCharToMultiByte(
                code_page: u32,
                flags: u32,
                wide_char: *const u16,
                wide_char_len: i32,
                multi_byte: *mut u8,
                multi_byte_len: i32,
                default_char: *const u8,
                used_default: *mut i32,
            ) -> i32;
        }

        unsafe {
            let wide_len = MultiByteToWideChar(
                code_page,
                0,
                bytes.as_ptr(),
                bytes.len() as i32,
                std::ptr::null_mut(),
                0,
            );
            if wide_len <= 0 {
                return String::from_utf8_lossy(bytes).into_owned().into_bytes();
            }
            let mut wide = vec![0u16; wide_len as usize];
            let written = MultiByteToWideChar(
                code_page,
                0,
                bytes.as_ptr(),
                bytes.len() as i32,
                wide.as_mut_ptr(),
                wide_len,
            );
            if written <= 0 {
                return String::from_utf8_lossy(bytes).into_owned().into_bytes();
            }
            wide.truncate(written as usize);

            let utf8_len = WideCharToMultiByte(
                CP_UTF8,
                0,
                wide.as_ptr(),
                wide.len() as i32,
                std::ptr::null_mut(),
                0,
                std::ptr::null(),
                std::ptr::null_mut(),
            );
            if utf8_len <= 0 {
                return String::from_utf8_lossy(bytes).into_owned().into_bytes();
            }
            let mut out = vec![0u8; utf8_len as usize];
            let converted = WideCharToMultiByte(
                CP_UTF8,
                0,
                wide.as_ptr(),
                wide.len() as i32,
                out.as_mut_ptr(),
                utf8_len,
                std::ptr::null(),
                std::ptr::null_mut(),
            );
            if converted <= 0 {
                return String::from_utf8_lossy(bytes).into_owned().into_bytes();
            }
            out.truncate(converted as usize);
            out
        }
    }
    #[cfg(not(windows))]
    {
        bytes.to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GBK bytes for 浣犲ソ涓栫晫, captured from `cmd /C echo 浣犲ソ涓栫晫` on a
    /// Chinese Windows console (see .tools/ffi-oracle measurements).
    const GBK_HELLO: &[u8] = &[0xc4, 0xe3, 0xba, 0xc3, 0xca, 0xc0, 0xbd, 0xe7];
    const UTF8_HELLO: &str = "\u{4f60}\u{597d}\u{4e16}\u{754c}";

    fn push_all(enc: Encoding, chunks: &[&[u8]]) -> Vec<u8> {
        let mut d = StreamDecoder::new(enc);
        let mut out = Vec::new();
        for c in chunks {
            out.extend_from_slice(&d.push(c));
        }
        out.extend_from_slice(&d.flush());
        out
    }

    #[test]
    fn parses_names_and_numbers() {
        assert_eq!(Encoding::from_name("auto"), Some(Encoding::Auto));
        assert_eq!(Encoding::from_name("UTF-8"), Some(Encoding::Utf8));
        assert_eq!(Encoding::from_name("gbk"), Some(Encoding::CodePage(936)));
        assert_eq!(Encoding::from_name("cp950"), Some(Encoding::CodePage(950)));
        assert_eq!(Encoding::from_name("936"), Some(Encoding::CodePage(936)));
        assert_eq!(Encoding::from_name("keep"), Some(Encoding::Keep));
        assert_eq!(Encoding::from_name("nonsense"), None);
        assert_eq!(Encoding::from_name("0"), None);
        assert_eq!(Encoding::CodePage(936).name(), "cp936");
    }

    #[test]
    fn ascii_is_never_altered() {
        for enc in [
            Encoding::Keep,
            Encoding::Utf8,
            Encoding::Auto,
            Encoding::Oem,
            Encoding::Ansi,
            Encoding::CodePage(936),
        ] {
            let got = push_all(enc, &[b"hello world\r\n"]);
            assert_eq!(got, b"hello world\r\n", "encoding {enc:?}");
        }
    }

    #[test]
    fn keep_mode_preserves_binary() {
        let binary: Vec<u8> = (0u8..=255).collect();
        let got = push_all(Encoding::Keep, &[&binary]);
        assert_eq!(got, binary);
    }

    #[test]
    fn auto_passes_through_valid_utf8() {
        let got = push_all(Encoding::Auto, &[UTF8_HELLO.as_bytes()]);
        assert_eq!(got, UTF8_HELLO.as_bytes());
    }

    #[test]
    #[cfg(windows)]
    fn auto_transcodes_gbk_to_utf8() {
        let got = push_all(Encoding::Auto, &[GBK_HELLO]);
        assert_eq!(String::from_utf8(got).unwrap(), UTF8_HELLO);
    }

    #[test]
    #[cfg(windows)]
    fn auto_transcodes_a_utf8_character_split_across_chunks() {
        // 浣?= e4 bd a0, cut after the second byte.
        let bytes = UTF8_HELLO.as_bytes();
        let got = push_all(Encoding::Auto, &[&bytes[..2], &bytes[2..]]);
        assert_eq!(String::from_utf8(got).unwrap(), UTF8_HELLO);
    }

    #[test]
    #[cfg(windows)]
    fn auto_transcodes_gbk_split_across_chunks() {
        let got = push_all(Encoding::Auto, &[&GBK_HELLO[..1], &GBK_HELLO[1..]]);
        assert_eq!(String::from_utf8(got).unwrap(), UTF8_HELLO);
    }

    #[test]
    #[cfg(windows)]
    fn gbk_split_after_a_lead_byte_is_held_back() {
        // Feed the first byte of a GBK pair alone in a code page mode; nothing
        // may be emitted until the pair is complete.
        let mut d = StreamDecoder::new(Encoding::CodePage(CP_GBK));
        let first = d.push(&GBK_HELLO[..1]);
        assert!(first.is_empty(), "lead byte must be held back, got {first:02x?}");
        let mut second = d.push(&GBK_HELLO[1..]);
        second.extend_from_slice(&d.flush());
        assert_eq!(String::from_utf8(second).unwrap(), UTF8_HELLO);
    }

    #[test]
    #[cfg(windows)]
    fn fixed_code_page_transcodes_regardless_of_utf8_validity() {
        let got = push_all(Encoding::CodePage(CP_GBK), &[GBK_HELLO]);
        assert_eq!(String::from_utf8(got).unwrap(), UTF8_HELLO);
    }

    #[test]
    fn mixed_ascii_and_non_utf8_is_transcoded_whole() {
        #[cfg(windows)]
        {
            let mut chunk = b"C:\\>".to_vec();
            chunk.extend_from_slice(GBK_HELLO);
            let got = push_all(Encoding::Auto, &[&chunk]);
            assert_eq!(String::from_utf8(got).unwrap(), format!("C:\\>{UTF8_HELLO}"));
        }
    }

    #[test]
    fn empty_input_produces_nothing() {
        for enc in [Encoding::Keep, Encoding::Auto, Encoding::CodePage(936)] {
            assert!(push_all(enc, &[b"", b""]).is_empty(), "encoding {enc:?}");
        }
    }

    #[test]
    fn code_page_resolution_never_panics() {
        let oem = system_code_page(true);
        let ansi = system_code_page(false);
        assert!(oem > 0 && ansi > 0, "oem={oem} ansi={ansi}");
        assert!(!decode_code_page(b"abc", oem).is_empty());
    }

    #[test]
    fn dbcs_prefix_detection() {
        // Pure ASCII is always complete.
        assert_eq!(dbcs_complete_prefix(b"abc"), 3);
        // A lone trailing lead byte is held back.
        assert_eq!(dbcs_complete_prefix(&[0xc4]), 0);
        assert_eq!(dbcs_complete_prefix(&[b'a', 0xc4]), 1);
        // Complete pairs are kept.
        assert_eq!(dbcs_complete_prefix(&[0xc4, 0xe3]), 2);
        assert_eq!(dbcs_complete_prefix(&[0xc4, 0xe3, 0xba]), 2);
        assert_eq!(dbcs_complete_prefix(&[b'a', 0xc4, 0xe3, b'b']), 4);
        assert_eq!(dbcs_complete_prefix(&[]), 0);
    }

    #[test]
    #[cfg(windows)]
    fn fixed_code_page_keeps_a_trailing_lead_byte_for_the_next_chunk() {
        let mut d = StreamDecoder::new(Encoding::CodePage(CP_GBK));
        // Everything except the trail byte of the last character.
        let first = d.push(&GBK_HELLO[..GBK_HELLO.len() - 1]);
        assert_eq!(
            String::from_utf8(first).unwrap(),
            "\u{4f60}\u{597d}\u{4e16}"
        );
        let mut rest = d.push(&GBK_HELLO[GBK_HELLO.len() - 1..]);
        rest.extend_from_slice(&d.flush());
        assert_eq!(String::from_utf8(rest).unwrap(), "\u{754c}");
    }
}
