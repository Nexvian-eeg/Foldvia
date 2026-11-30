#![cfg(windows)]
#[path = "../../../test-support/windows_clipboard.rs"]
mod isolated;
use foldvia_platform::clipboard::{read_text, set_text};
use foldvia_protocol::clipboard::MAX_TEXT_BYTES;
#[test]
#[ignore = "real Windows clipboard in a private noninteractive window station; user clipboard is never changed"]
fn native_clipboard_unicode_bounds_and_malformed_utf16() {
    let before = clipboard_win::seq_num();
    isolated::run(|_| {
        assert!(read_text().unwrap().is_none());
        let value = "Foldvia 中文😀\r\n".repeat(1024);
        set_text(&value).unwrap();
        assert_eq!(*read_text().unwrap().unwrap(), value);
        assert!(set_text("a\0b").is_err());
        assert_eq!(*read_text().unwrap().unwrap(), value);
        let max = "x".repeat(MAX_TEXT_BYTES);
        set_text(&max).unwrap();
        assert_eq!(*read_text().unwrap().unwrap(), max);
        set_text(&"x".repeat(MAX_TEXT_BYTES + 1)).unwrap();
        assert!(read_text().is_err());
        // A producer can allocate far more than its terminated text needs.
        let mut padded = vec![0xa5; MAX_TEXT_BYTES * 3];
        padded[..8].copy_from_slice(&[b'o', 0, b'k', 0, 0, 0, 0, 0]);
        clipboard_win::set_clipboard(
            clipboard_win::formats::RawData(clipboard_win::formats::CF_UNICODETEXT),
            &padded,
        )
        .unwrap();
        assert_eq!(&**read_text().unwrap().unwrap(), "ok");
        let unterminated = vec![0x41; 2 * (MAX_TEXT_BYTES + 1)];
        for raw in [&[0u8, 0xd8, 0, 0][..], &unterminated[..]] {
            clipboard_win::set_clipboard(
                clipboard_win::formats::RawData(clipboard_win::formats::CF_UNICODETEXT),
                raw,
            )
            .unwrap();
            assert!(read_text().is_err());
        }
        set_text("valid after errors").unwrap();
        assert_eq!(&**read_text().unwrap().unwrap(), "valid after errors");
    });
    assert_eq!(
        before,
        clipboard_win::seq_num(),
        "interactive user clipboard changed during isolated check"
    );
    println!(
        "actual isolated clipboard: Unicode, 64 KiB boundary, invalid UTF-16/NUL/unterminated data and lock cleanup passed; interactive sequence unchanged"
    );
}
