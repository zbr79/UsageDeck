//! "Export…": the standard save dialog, then the file on a worker thread.

use super::load::{self, Request};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use usagedeck_core::store::write_file_atomic;
use windows::core::{w, PCWSTR, PWSTR};
use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{CoCreateInstance, CoTaskMemFree, CLSCTX_INPROC_SERVER};
use windows::Win32::UI::Shell::Common::COMDLG_FILTERSPEC;
use windows::Win32::UI::Shell::{
    FOLDERID_Documents, FileSaveDialog, IFileSaveDialog, IShellItem, SHGetKnownFolderItem,
    FOS_FORCEFILESYSTEM, FOS_NOREADONLYRETURN, FOS_OVERWRITEPROMPT, KF_FLAG_DEFAULT,
    SIGDN_FILESYSPATH,
};

static RESULT: Mutex<Option<Result<(), String>>> = Mutex::new(None);

/// "usagedeck-usage-30-days-2026-12-30.csv"
pub fn file_name(request: &Request, today: chrono::NaiveDate) -> String {
    format!(
        "usagedeck-{}-{}-{}.csv",
        if request.demo { "sample" } else { "usage" },
        request.range.label().replace(' ', "-"),
        today.format("%Y-%m-%d")
    )
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Ask where to save. None when it was cancelled. Runs a message loop, so call it outside any
/// borrow of the window's state.
pub fn pick_file(owner: HWND, request: &Request) -> Option<PathBuf> {
    let name = wide(&file_name(request, chrono::Local::now().date_naive()));
    let title = wide(&format!("Export usage of the last {}", request.range.label()));
    // SAFETY: plain use of the shell's save dialog on the UI thread, which main made a COM
    // apartment; every string outlives the call it is passed to.
    let picked = unsafe {
        (|| -> windows::core::Result<PWSTR> {
            let dialog: IFileSaveDialog =
                CoCreateInstance(&FileSaveDialog, None, CLSCTX_INPROC_SERVER)?;
            let types = [COMDLG_FILTERSPEC {
                pszName: w!("CSV table"),
                pszSpec: w!("*.csv"),
            }];
            dialog.SetFileTypes(&types)?;
            dialog.SetDefaultExtension(w!("csv"))?;
            dialog.SetFileName(PCWSTR(name.as_ptr()))?;
            dialog.SetTitle(PCWSTR(title.as_ptr()))?;
            dialog.SetOptions(
                dialog.GetOptions()?
                    | FOS_OVERWRITEPROMPT
                    | FOS_FORCEFILESYSTEM
                    | FOS_NOREADONLYRETURN,
            )?;
            // Only until something was saved once; Windows then remembers the folder.
            let documents: windows::core::Result<IShellItem> =
                SHGetKnownFolderItem(&FOLDERID_Documents, KF_FLAG_DEFAULT, None);
            if let Ok(folder) = documents {
                let _ = dialog.SetDefaultFolder(&folder);
            }
            dialog.Show(Some(owner))?;
            dialog.GetResult()?.GetDisplayName(SIGDN_FILESYSPATH)
        })()
    };
    let Ok(picked) = picked else {
        return None;
    };
    // SAFETY: the shell gave us this string to read once and free.
    unsafe {
        let path = picked.to_string().ok();
        CoTaskMemFree(Some(picked.0 as *const _));
        path.map(PathBuf::from)
    }
}

/// Write the CSV on a worker thread. `done` runs there afterwards; the result is in [`take`].
pub fn start(request: Request, path: PathBuf, done: fn()) {
    let spawned = std::thread::Builder::new()
        .name("usagedeck-usage-export".into())
        .spawn(move || {
            let result = std::panic::catch_unwind(|| write(&request, &path))
                .unwrap_or_else(|_| Err("unexpected error".to_string()));
            finish(result, done);
        });
    if let Err(e) = spawned {
        finish(Err(e.to_string()), done);
    }
}

fn finish(result: Result<(), String>, done: fn()) {
    if let Err(e) = &result {
        log::warn!("usage export failed: {e}");
    }
    *RESULT.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
    done();
}

pub fn take() -> Option<Result<(), String>> {
    RESULT.lock().unwrap_or_else(|e| e.into_inner()).take()
}

fn write(request: &Request, path: &Path) -> Result<(), String> {
    let text = load::csv(request, load::now_ms()).ok_or("there is nothing to export")?;
    write_file_atomic(path, text.as_bytes()).map_err(|e| reason(&e))
}

/// "Access is denied." without the number behind it.
fn reason(e: &std::io::Error) -> String {
    let text = e.to_string();
    text.split(" (os error").next().unwrap_or(&text).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use usagedeck_core::usage::report::Range;

    fn request(demo: bool, range: Range) -> Request {
        Request {
            id: 1,
            demo,
            range,
            hidden: Vec::new(),
            limits: false,
        }
    }

    #[test]
    fn the_suggested_name_says_what_is_inside() {
        let day = chrono::NaiveDate::from_ymd_opt(2026, 12, 30).unwrap();
        assert_eq!(
            file_name(&request(false, Range::Month), day),
            "usagedeck-usage-30-days-2026-12-30.csv"
        );
        assert_eq!(
            file_name(&request(true, Range::Year), day),
            "usagedeck-sample-1-year-2026-12-30.csv"
        );
    }

    #[test]
    fn an_export_is_written_whole_or_not_at_all() {
        let dir = std::env::temp_dir().join(format!("usagedeck-export-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("out.csv");
        write(&request(true, Range::Week), &file).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        assert!(text.starts_with("sample data,tool,tokens,cost_usd\r\n"));
        assert!(text.lines().count() > 5, "{text}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1, "no leftovers");

        // A folder in the way: a reason to read, and no half file.
        let taken = dir.join("taken.csv");
        std::fs::create_dir_all(&taken).unwrap();
        let error = write(&request(true, Range::Week), &taken).unwrap_err();
        assert!(!error.is_empty() && !error.contains("os error"), "{error}");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
