//! System clipboard helpers:
//! - Copy text via OSC 52 (works in most modern terminals, including over ssh)
//!   plus `pbcopy` on macOS for Terminal.app.
//! - Read images from the system clipboard on macOS (`osascript` JXA + AppKit)
//!   and Linux (`wl-paste` / `xclip`).

use std::io::Write;
use std::path::PathBuf;

const B64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

/// Image content retrieved from the system clipboard.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClipboardImage {
    /// Raw encoded image bytes (PNG, JPEG, GIF, or WebP).
    Bytes { data: Vec<u8>, mime_type: String },
    /// A local file path copied to the clipboard (e.g. Finder Cmd-C). Only the
    /// macOS reader produces this.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    File(PathBuf),
}

pub fn base64(data: &[u8]) -> String {
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let n = chunk
            .iter()
            .enumerate()
            .fold(0u32, |n, (i, b)| n | (*b as u32) << (16 - 8 * i));
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(B64[(n >> (18 - 6 * i) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

/// Decode standard RFC 4648 base64 (ignoring ASCII whitespace).
pub fn base64_decode(input: &str) -> Option<Vec<u8>> {
    let mut vals = Vec::with_capacity(input.len());
    let mut pad = 0usize;
    for b in input.bytes() {
        if b.is_ascii_whitespace() {
            continue;
        }
        if b == b'=' {
            pad += 1;
            continue;
        }
        if pad > 0 {
            return None;
        }
        let v = match b {
            b'A'..=b'Z' => b - b'A',
            b'a'..=b'z' => b - b'a' + 26,
            b'0'..=b'9' => b - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        vals.push(v);
    }
    let total = vals.len() + pad;
    if !total.is_multiple_of(4) || pad > 2 {
        return None;
    }
    let mut out = Vec::with_capacity((total / 4) * 3);
    let (chunks, rem) = vals.as_chunks::<4>();
    for c in chunks {
        let n =
            ((c[0] as u32) << 18) | ((c[1] as u32) << 12) | ((c[2] as u32) << 6) | (c[3] as u32);
        out.push((n >> 16) as u8);
        out.push((n >> 8) as u8);
        out.push(n as u8);
    }
    match rem {
        [] => {}
        [a, b] if pad == 2 => {
            let n = ((*a as u32) << 18) | ((*b as u32) << 12);
            out.push((n >> 16) as u8);
        }
        [a, b, c] if pad == 1 => {
            let n = ((*a as u32) << 18) | ((*b as u32) << 12) | ((*c as u32) << 6);
            out.push((n >> 16) as u8);
            out.push((n >> 8) as u8);
        }
        _ => return None,
    }
    Some(out)
}

pub fn copy(text: &str) -> std::io::Result<()> {
    let mut out = std::io::stdout();
    write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes()))?;
    out.flush()?;
    #[cfg(target_os = "macos")]
    if let Ok(mut child) = std::process::Command::new("pbcopy")
        .stdin(std::process::Stdio::piped())
        .spawn()
    {
        if let Some(mut stdin) = child.stdin.take() {
            let _ = stdin.write_all(text.as_bytes());
        }
        let _ = child.wait();
    }
    Ok(())
}

/// Read an image from the system clipboard. Returns `Ok(None)` when the
/// clipboard does not currently hold an image.
pub fn read_image() -> Result<Option<ClipboardImage>, String> {
    #[cfg(target_os = "macos")]
    {
        read_image_macos()
    }
    #[cfg(target_os = "linux")]
    {
        read_image_linux()
    }
    #[cfg(not(any(target_os = "macos", target_os = "linux")))]
    {
        Err("clipboard image paste is not supported on this platform".to_string())
    }
}

#[cfg(target_os = "macos")]
fn read_image_macos() -> Result<Option<ClipboardImage>, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    let tmp = std::env::temp_dir().join(format!(
        "mijote-clip-{}-{nanos}-{seq}.img",
        std::process::id()
    ));

    // Check `public.file-url` first so copying a file in Finder yields the
    // real file instead of Finder's thumbnail icon in `public.tiff`.
    const SCRIPT: &str = r#"
ObjC.import("AppKit");
function run(argv) {
  var outPath = argv[0];
  var pb = $.NSPasteboard.generalPasteboard;
  var fileUrl = pb.stringForType("public.file-url");
  if (fileUrl && !fileUrl.isNil()) {
    var u = $.NSURL.URLWithString(fileUrl);
    if (u && !u.isNil()) {
      var resolved = u.filePathURL;
      var p = (resolved && !resolved.isNil()) ? resolved.path : u.path;
      if (p && !p.isNil()) {
        return "file:" + ObjC.unwrap(p);
      }
    }
    return "none";
  }
  var direct = [
    ["public.png", "image/png"],
    ["public.jpeg", "image/jpeg"],
    ["com.compuserve.gif", "image/gif"],
    ["org.webmproject.webp", "image/webp"]
  ];
  for (var i = 0; i < direct.length; i++) {
    var d = pb.dataForType(direct[i][0]);
    if (d && !d.isNil() && d.length > 0) {
      if (d.writeToFileAtomically(outPath, true)) {
        return "mime:" + direct[i][1];
      }
    }
  }
  var tiff = pb.dataForType("public.tiff");
  if (tiff && !tiff.isNil() && tiff.length > 0) {
    var rep = $.NSBitmapImageRep.imageRepWithData(tiff);
    if (rep && !rep.isNil()) {
      var png = rep.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $({}));
      if (png && !png.isNil() && png.length > 0 && png.writeToFileAtomically(outPath, true)) {
        return "mime:image/png";
      }
    }
  }
  var fallbacks = ["public.heic", "com.microsoft.bmp"];
  for (var j = 0; j < fallbacks.length; j++) {
    var raw = pb.dataForType(fallbacks[j]);
    if (raw && !raw.isNil() && raw.length > 0) {
      var img = $.NSImage.alloc.initWithData(raw);
      if (img && !img.isNil()) {
        var t = img.TIFFRepresentation;
        if (t && !t.isNil()) {
          var r = $.NSBitmapImageRep.imageRepWithData(t);
          if (r && !r.isNil()) {
            var p2 = r.representationUsingTypeProperties($.NSBitmapImageFileTypePNG, $({}));
            if (p2 && !p2.isNil() && p2.length > 0 && p2.writeToFileAtomically(outPath, true)) {
              return "mime:image/png";
            }
          }
        }
      }
    }
  }
  return "none";
}
"#;

    let out = std::process::Command::new("osascript")
        .args(["-l", "JavaScript", "-e", SCRIPT, "--"])
        .arg(&tmp)
        .output()
        .map_err(|e| format!("failed to run osascript: {e}"))?;

    let read_result = if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if stderr.is_empty() {
            "failed to inspect clipboard".to_string()
        } else {
            stderr
        })
    } else {
        let stdout = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if stdout == "none" || stdout.is_empty() {
            Ok(None)
        } else if let Some(path) = stdout.strip_prefix("file:") {
            let p = PathBuf::from(path);
            if crate::files::is_image_path(&p) {
                Ok(Some(ClipboardImage::File(p)))
            } else {
                Ok(None)
            }
        } else if let Some(mime) = stdout.strip_prefix("mime:") {
            let data =
                std::fs::read(&tmp).map_err(|e| format!("failed to read clipboard image: {e}"))?;
            if data.is_empty() {
                Ok(None)
            } else {
                Ok(Some(ClipboardImage::Bytes {
                    data,
                    mime_type: mime.to_string(),
                }))
            }
        } else {
            Ok(None)
        }
    };

    let _ = std::fs::remove_file(&tmp);
    read_result
}

#[cfg(target_os = "linux")]
fn read_image_linux() -> Result<Option<ClipboardImage>, String> {
    const PREF: &[&str] = &["image/png", "image/jpeg", "image/webp", "image/gif"];

    // Wayland first when WAYLAND_DISPLAY is set.
    if std::env::var_os("WAYLAND_DISPLAY").is_some() {
        if let Ok(types) = std::process::Command::new("wl-paste")
            .arg("--list-types")
            .output()
        {
            if types.status.success() {
                let listing = String::from_utf8_lossy(&types.stdout);
                if let Some(&mime) = PREF
                    .iter()
                    .find(|&&m| listing.lines().any(|l| l.trim() == m))
                {
                    let out = std::process::Command::new("wl-paste")
                        .args(["--no-newline", "--type", mime])
                        .output()
                        .map_err(|e| format!("wl-paste failed: {e}"))?;
                    if out.status.success() && !out.stdout.is_empty() {
                        return Ok(Some(ClipboardImage::Bytes {
                            data: out.stdout,
                            mime_type: mime.to_string(),
                        }));
                    }
                }
                return Ok(None);
            }
        }
    }

    // X11 via xclip.
    if let Ok(targets) = std::process::Command::new("xclip")
        .args(["-selection", "clipboard", "-t", "TARGETS", "-o"])
        .output()
    {
        if targets.status.success() {
            let listing = String::from_utf8_lossy(&targets.stdout);
            if let Some(&mime) = PREF
                .iter()
                .find(|&&m| listing.lines().any(|l| l.trim() == m))
            {
                let out = std::process::Command::new("xclip")
                    .args(["-selection", "clipboard", "-t", mime, "-o"])
                    .output()
                    .map_err(|e| format!("xclip failed: {e}"))?;
                if out.status.success() && !out.stdout.is_empty() {
                    return Ok(Some(ClipboardImage::Bytes {
                        data: out.stdout,
                        mime_type: mime.to_string(),
                    }));
                }
            }
            return Ok(None);
        }
    }

    Err("no clipboard image tool found (install wl-clipboard or xclip)".to_string())
}

#[cfg(test)]
mod tests {
    use super::{base64, base64_decode};

    #[test]
    fn base64_matches_rfc4648_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
    }

    #[test]
    fn base64_decode_round_trips_and_rejects_invalid() {
        for raw in [
            b"".as_slice(),
            b"f",
            b"fo",
            b"foo",
            b"foobar",
            &[0, 1, 2, 253, 254, 255],
        ] {
            assert_eq!(base64_decode(&base64(raw)).as_deref(), Some(raw));
        }
        assert!(base64_decode("Zg=").is_none());
        assert!(base64_decode("!!!").is_none());
        assert!(base64_decode("Zg==A").is_none());
    }
}
