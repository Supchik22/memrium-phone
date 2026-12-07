//! A file dropped on the window. A picture is put on the phone's clipboard and pasted into the field that has the cursor
//! (nothing is clicked: a drop must not press whatever lies under it); the copy on the phone is removed later and the
//! text that was on the clipboard is put back. Anything else goes to Download.

use crate::session::{run, Control};
use std::path::Path;
use std::time::Duration;

const DIR: &str = "/storage/emulated/0/Pictures/MemriumDrop";
/// How long the picture stays on the phone: a messenger may read it only when "send" is pressed.
const KEEP_SECONDS: u32 = 600;
/// Time the program gets to take the paste before the clipboard changes back.
const TAKES: Duration = Duration::from_millis(3500);
const KEY_PASTE: u32 = 279;

pub fn is_picture(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| ["png", "jpg", "jpeg", "webp", "gif"].iter().any(|x| e.eq_ignore_ascii_case(x)))
}

/// A name of our own on the phone: nothing of the file's name reaches the phone's shell.
pub fn remote_name(path: &Path, stamp: u128) -> String {
    let ext: String = path.extension().and_then(|e| e.to_str()).unwrap_or("png").chars().filter(char::is_ascii_alphanumeric).take(5).collect();
    format!("{DIR}/drop-{stamp}.{}", ext.to_ascii_lowercase())
}

/// Removes the file after `seconds`, by the phone itself, whether this window is still open then or not.
fn remove_later(remote: &str, seconds: u32) {
    let _ = run(&["shell", &format!("nohup sh -c 'sleep {seconds}; rm -f {remote}' >/dev/null 2>&1 &")]);
}

fn to_download(path: &Path) -> Result<String, String> {
    run(&["push", path.to_str().ok_or("the name is not text")?, "/storage/emulated/0/Download/"])?;
    Ok("Saved to the phone's Download".into())
}

pub fn drop_file(control: &Control, path: &Path) -> Result<String, String> {
    if !is_picture(path) {
        return to_download(path);
    }
    let stamp = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos());
    let remote = remote_name(path, stamp);
    run(&["shell", &format!("mkdir -p {DIR}")])?;
    run(&["push", path.to_str().ok_or("the name is not text")?, &remote])?;
    // read before it is replaced (only text can be read and put back)
    let before = control.get_clipboard();
    let answer = run(&["shell", &format!("am broadcast -n ua.memrium.mobile/.PasteReceiver --es path {remote}")])?;
    if !answer.contains("result=1") {
        remove_later(&remote, 0);
        return to_download(path);
    }
    control.key(KEY_PASTE, 0);
    remove_later(&remote, KEEP_SECONDS);
    std::thread::sleep(TAKES);
    // our picture leaves the clipboard either way
    control.set_clipboard(before.as_deref().unwrap_or(""), false);
    Ok(if before.is_some() { "Pasted; your clipboard is back".into() } else { "Pasted".into() })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_phone_only_ever_sees_our_names() {
        let n = remote_name(Path::new("/tmp/a b'; rm -rf x.P'NG"), 7);
        assert_eq!(n, "/storage/emulated/0/Pictures/MemriumDrop/drop-7.png");
        assert!(is_picture(Path::new("x.JPG")) && !is_picture(Path::new("x.pdf")));
    }
}
