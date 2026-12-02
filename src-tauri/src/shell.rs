//! Thin wrappers around the Windows shell: launching, icons, desktop scan.

use base64::{engine::general_purpose::STANDARD, Engine};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    ffi::c_void,
    fs,
    mem::size_of,
    os::windows::process::CommandExt,
    path::{Path, PathBuf},
    process::Command,
    thread,
    time::Duration,
};
use windows::{
    core::{Interface, GUID, PCWSTR},
    Win32::{
        Foundation::SIZE,
        Graphics::Gdi::{
            DeleteObject, GetDC, GetDIBits, GetObjectW, ReleaseDC, BITMAP, BITMAPINFO,
            BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HGDIOBJ,
        },
        System::Com::{
            CoCreateInstance, CoInitializeEx, CoTaskMemFree, CoUninitialize, IBindCtx, IPersistFile, CLSCTX_INPROC_SERVER,
            COINIT_APARTMENTTHREADED, STGM_READ,
        },
        UI::{
            Shell::{
                FOLDERID_CommonPrograms, FOLDERID_Desktop, FOLDERID_Programs, FOLDERID_PublicDesktop, IShellItemImageFactory,
                SHCreateItemFromIDList, SHCreateItemFromParsingName, SHGetKnownFolderPath, ILFree, IShellItem, IShellLinkW,
                SHGetIDListFromObject, ShellExecuteExW, ShellLink, KF_FLAG_DEFAULT, SEE_MASK_FLAG_NO_UI, SEE_MASK_INVOKEIDLIST,
                SHELLEXECUTEINFOW, SIGDN_DESKTOPABSOLUTEPARSING, SIIGBF, SIIGBF_ICONONLY,
            },
            WindowsAndMessaging::SW_SHOWNORMAL,
        },
    },
};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const RUN_KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE: &str = "ShortcutLauncher";
/// Icons are requested at the largest size Windows has (256 px) and stored at half that, so they stay sharp on high-DPI screens.
const ICON_SIZE: i32 = 256;
const STORED_SIZE: usize = 128;

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn extension_of(path: &Path) -> String {
    path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

/// Opens a file, folder, URL or shortcut with its default handler.
pub fn launch(target: &str, args: &str, admin: bool) -> Result<(), String> {
    let verb = wide(if admin { "runas" } else { "open" });
    let file = wide(target);
    let params = wide(args);
    let ext = extension_of(Path::new(target));

    let is_binary = matches!(ext.as_str(), "exe" | "bat" | "cmd" | "com");
    let dir = if is_binary {
        Path::new(target)
            .parent()
            .and_then(|p| p.to_str())
            .filter(|p| !p.is_empty())
            .map(wide)
    } else {
        None
    };

    // Programs, shortcuts and apps report problems back here instead of in a Windows pop-up (for a broken
    // shortcut Windows would otherwise start a slow search and offer to delete it). Documents keep the
    // normal behaviour, so Windows can still ask which app should open an unknown file type.
    let quiet = is_binary || target.starts_with("shell:") || matches!(ext.as_str(), "lnk" | "url" | "appref-ms") || is_web_address(target);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: if quiet { SEE_MASK_FLAG_NO_UI } else { 0 },
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        lpParameters: if args.trim().is_empty() { PCWSTR::null() } else { PCWSTR(params.as_ptr()) },
        lpDirectory: dir.as_ref().map_or(PCWSTR::null(), |d| PCWSTR(d.as_ptr())),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.map_err(|e| launch_error(&e, target, admin))
}

/// A readable message for why Windows could not open something.
fn launch_error(e: &windows::core::Error, target: &str, admin: bool) -> String {
    let code = (e.code().0 as u32) & 0xFFFF;
    match code {
        2 | 3 => format!("Windows could not find \"{target}\". It was probably moved, renamed or uninstalled."),
        1_223 if admin => "The administrator prompt was cancelled".into(),
        1_223 => "Opening was cancelled".into(),
        5 => format!("Windows refused to open \"{target}\" (access denied)."),
        1_155 => format!("No app is set up to open \"{target}\"."),
        193 | 216 => format!("\"{target}\" is not a program that can run on this PC."),
        // ERROR_CLOUD_FILE_*: the file is an online-only OneDrive placeholder that could not be downloaded.
        358..=406 => format!(
            "\"{target}\" is stored online only and OneDrive could not download it. Make sure OneDrive is running, \
             or right-click your shortcuts folder in Explorer and choose \"Always keep on this device\"."
        ),
        _ => format!("Could not open \"{target}\": {}", e.message().trim()),
    }
}

/// Opens the standard Windows "Properties" window for a file or folder.
pub fn show_properties(target: &str) -> Result<(), String> {
    if !Path::new(target).exists() {
        return Err("This shortcut points to something that no longer exists".into());
    }
    let verb = wide("properties");
    let file = wide(target);
    let mut info = SHELLEXECUTEINFOW {
        cbSize: size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_INVOKEIDLIST | SEE_MASK_FLAG_NO_UI,
        lpVerb: PCWSTR(verb.as_ptr()),
        lpFile: PCWSTR(file.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe { ShellExecuteExW(&mut info) }.map_err(|e| format!("Could not open the properties: {e}"))
}

/// Shows the target in Explorer with the file selected.
pub fn reveal(target: &str) -> Result<(), String> {
    let path = Path::new(target);
    let mut cmd = Command::new("explorer.exe");
    if path.is_dir() {
        cmd.arg(target);
    } else if path.exists() {
        cmd.raw_arg(format!("/select,\"{target}\""));
    } else {
        return Err("This shortcut points to something that no longer exists".into());
    }
    cmd.spawn().map(|_| ()).map_err(|e| e.to_string())
}

/// The shell hands out icons unreliably when many threads ask at once, so they are fetched one at a time.
static ICON_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Returns the shell icon of a path as a `data:image/png` URL.
pub fn icon_data_url(path: &str) -> Option<String> {
    if !path.starts_with("shell:") && !Path::new(path).exists() {
        return None;
    }
    let _one_at_a_time = ICON_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    unsafe {
        let com_ready = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let mut png = None;
        for attempt in 0..3 {
            png = icon_png(path);
            if png.is_some() {
                break;
            }
            thread::sleep(Duration::from_millis(40 * (attempt + 1)));
        }
        if com_ready {
            CoUninitialize();
        }
        png.map(|bytes| format!("data:image/png;base64,{}", STANDARD.encode(bytes)))
    }
}

/// Raw straight-alpha RGBA pixels of the shell icon for `path`, as `(pixels, width, height)`.
unsafe fn icon_pixels(path: &str, size: i32, flags: SIIGBF) -> Option<(Vec<u8>, usize, usize)> {
    let path_w = wide(path);
    let factory: IShellItemImageFactory =
        SHCreateItemFromParsingName(PCWSTR(path_w.as_ptr()), None::<&IBindCtx>).ok()?;
    let bitmap = factory.GetImage(SIZE { cx: size, cy: size }, flags).ok()?;
    let handle = HGDIOBJ(bitmap.0);

    let mut info = BITMAP::default();
    if GetObjectW(handle, size_of::<BITMAP>() as i32, Some(&mut info as *mut _ as *mut c_void)) == 0 {
        let _ = DeleteObject(handle);
        return None;
    }
    let (width, height) = (info.bmWidth, info.bmHeight);

    let mut header = BITMAPINFO::default();
    header.bmiHeader = BITMAPINFOHEADER {
        biSize: size_of::<BITMAPINFOHEADER>() as u32,
        biWidth: width,
        biHeight: -height,
        biPlanes: 1,
        biBitCount: 32,
        biCompression: BI_RGB.0,
        ..Default::default()
    };

    let mut pixels = vec![0u8; (width * height * 4) as usize];
    let hdc = GetDC(None);
    let rows = GetDIBits(
        hdc,
        bitmap,
        0,
        height as u32,
        Some(pixels.as_mut_ptr() as *mut c_void),
        &mut header,
        DIB_RGB_COLORS,
    );
    ReleaseDC(None, hdc);
    let _ = DeleteObject(handle);
    if rows == 0 {
        return None;
    }

    // BGRA (premultiplied) -> RGBA (straight). Some icons carry no alpha at all.
    let opaque = pixels.chunks_exact(4).all(|p| p[3] == 0);
    for p in pixels.chunks_exact_mut(4) {
        p.swap(0, 2);
        if opaque {
            p[3] = 255;
        } else if p[3] > 0 && p[3] < 255 {
            let a = p[3] as u32;
            for c in &mut p[..3] {
                *c = ((*c as u32 * 255) / a).min(255) as u8;
            }
        }
    }
    Some((pixels, width as usize, height as usize))
}

unsafe fn icon_png(path: &str) -> Option<Vec<u8>> {
    let (pixels, width, height) = icon_pixels(path, ICON_SIZE, SIIGBF_ICONONLY)?;
    let (pixels, width, height) = tidy_icon(pixels, width, height);

    let mut out = Vec::new();
    let mut encoder = png::Encoder::new(&mut out, width as u32, height as u32);
    encoder.set_color(png::ColorType::Rgba);
    encoder.set_depth(png::BitDepth::Eight);
    encoder.set_compression(png::Compression::Best);
    encoder.set_adaptive_filter(png::AdaptiveFilterType::Adaptive);
    encoder.write_header().ok()?.write_image_data(&pixels).ok()?;
    Some(out)
}

/// Box-filter downscale of a square straight-alpha RGBA image to `to` x `to` (the size must divide evenly).
fn downscale(src: &[u8], from: usize, to: usize) -> Vec<u8> {
    let k = from / to;
    let mut out = vec![0u8; to * to * 4];
    for y in 0..to {
        for x in 0..to {
            let (mut r, mut g, mut b, mut a) = (0u32, 0u32, 0u32, 0u32);
            for dy in 0..k {
                for dx in 0..k {
                    let p = &src[((y * k + dy) * from + x * k + dx) * 4..][..4];
                    let alpha = p[3] as u32;
                    r += p[0] as u32 * alpha;
                    g += p[1] as u32 * alpha;
                    b += p[2] as u32 * alpha;
                    a += alpha;
                }
            }
            let o = (y * to + x) * 4;
            if a > 0 {
                out[o] = (r / a) as u8;
                out[o + 1] = (g / a) as u8;
                out[o + 2] = (b / a) as u8;
            }
            out[o + 3] = (a / (k * k) as u32) as u8;
        }
    }
    out
}

/// The frame is made of faint, neutral pixels: a dark outer line and white rings inside it.
fn is_frame_pixel(p: &[u8]) -> bool {
    let lightest = p[0].max(p[1]).max(p[2]);
    let darkest = p[0].min(p[1]).min(p[2]);
    p[3] >= 1 && p[3] <= 90 && (darkest >= 245 || lightest <= 10)
}

/// Cleans up what Windows returns for an icon.
///
/// * Icons with a real high-resolution image come back full size and are only scaled down to `STORED_SIZE`.
/// * Older icons only have a small (about 48 px) image. Windows centers that in a big canvas and draws a faint
///   white frame around the canvas. The frame is removed and the canvas is cropped to the artwork.
fn tidy_icon(mut px: Vec<u8>, w: usize, h: usize) -> (Vec<u8>, usize, usize) {
    let at = |x: usize, y: usize| (y * w + x) * 4;
    let top_row_framed = (0..w).filter(|&x| is_frame_pixel(&px[at(x, 0)..at(x, 0) + 4])).count() * 10 >= w * 6;

    if top_row_framed {
        let band = (w.min(h) / 24).max(3);
        for y in 0..h {
            for x in 0..w {
                // The corners blend the dark and white rings into grey, so clear every faint pixel in the band.
                if (x < band || y < band || x >= w - band || y >= h - band) && px[at(x, y) + 3] <= 90 {
                    px[at(x, y) + 3] = 0;
                }
            }
        }
    }

    let (mut x0, mut y0, mut x1, mut y1) = (w, h, 0, 0);
    for y in 0..h {
        for x in 0..w {
            if px[at(x, y) + 3] > 8 {
                x0 = x0.min(x);
                y0 = y0.min(y);
                x1 = x1.max(x);
                y1 = y1.max(y);
            }
        }
    }
    if x1 < x0 || y1 < y0 {
        return (px, w, h);
    }

    let (bw, bh) = (x1 - x0 + 1, y1 - y0 + 1);
    let side = bw.max(bh);
    let fills_canvas = side * 100 >= w.min(h) * 90;
    if (top_row_framed || side * 100 < w.min(h) * 35) && !fills_canvas {
        let margin = (side * 6 / 100).max(1);
        let out = side + 2 * margin;
        let mut canvas = vec![0u8; out * out * 4];
        let (ox, oy) = (margin + (side - bw) / 2, margin + (side - bh) / 2);
        for y in 0..bh {
            for x in 0..bw {
                let from = at(x0 + x, y0 + y);
                let to = ((oy + y) * out + ox + x) * 4;
                canvas[to..to + 4].copy_from_slice(&px[from..from + 4]);
            }
        }
        return (canvas, out, out);
    }

    if w == h && w > STORED_SIZE && w % STORED_SIZE == 0 {
        return (downscale(&px, w, STORED_SIZE), STORED_SIZE, STORED_SIZE);
    }
    (px, w, h)
}

#[derive(Serialize)]
pub struct DesktopEntry {
    name: String,
    path: String,
}

unsafe fn known_folder(id: &GUID) -> Option<PathBuf> {
    let raw = SHGetKnownFolderPath(id, KF_FLAG_DEFAULT, None).ok()?;
    let path = raw.to_string().ok().map(PathBuf::from);
    CoTaskMemFree(Some(raw.0 as *const c_void));
    path
}

fn normalize_path(p: &Path) -> String {
    p.to_string_lossy().replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

/// Every folder that counts as "the desktop": the user's (also when OneDrive redirects or renames it) and the shared one.
pub fn desktop_dirs() -> Vec<PathBuf> {
    // Testing aid: `SHORTCUT_LAUNCHER_DESKTOP` replaces the real desktop folders (separate paths with ';').
    if let Some(custom) = std::env::var_os("SHORTCUT_LAUNCHER_DESKTOP") {
        return std::env::split_paths(&custom).filter(|d| d.is_dir()).collect();
    }
    let mut dirs: Vec<PathBuf> = unsafe {
        [known_folder(&FOLDERID_Desktop), known_folder(&FOLDERID_PublicDesktop)].into_iter().flatten().collect()
    };
    for (var, sub) in [("USERPROFILE", "Desktop"), ("OneDrive", "Desktop"), ("PUBLIC", "Desktop")] {
        if let Ok(base) = std::env::var(var) {
            dirs.push(Path::new(&base).join(sub));
        }
    }
    let mut seen = HashSet::new();
    dirs.retain(|d| d.is_dir() && seen.insert(normalize_path(d)));
    dirs
}

fn collect_entries(dir: &Path, seen: &mut HashSet<String>, out: &mut Vec<DesktopEntry>) {
    let Ok(read) = fs::read_dir(dir) else { return };
    for entry in read.flatten() {
        let path = entry.path();
        let file_name = entry.file_name().to_string_lossy().into_owned();
        if file_name.eq_ignore_ascii_case("desktop.ini") || file_name.starts_with('.') {
            continue;
        }
        let Some(full) = path.to_str().map(str::to_owned) else { continue };
        if !seen.insert(full.to_lowercase()) {
            continue;
        }
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        let name = if ext == "lnk" || ext == "url" {
            path.file_stem().and_then(|s| s.to_str()).unwrap_or(&file_name).to_owned()
        } else {
            file_name
        };
        out.push(DesktopEntry { name, path: full });
    }
}

/// Lists everything on the user's and the public desktop (files, folders and shortcuts).
pub fn desktop_shortcuts() -> Vec<DesktopEntry> {
    let (mut seen, mut entries) = (HashSet::new(), Vec::new());
    for dir in desktop_dirs() {
        collect_entries(&dir, &mut seen, &mut entries);
    }
    entries.sort_by_key(|e| e.name.to_lowercase());
    entries
}

/// Lists the files and folders directly inside `folder`.
pub fn folder_entries(folder: &str) -> Vec<DesktopEntry> {
    let (mut seen, mut entries) = (HashSet::new(), Vec::new());
    collect_entries(Path::new(folder), &mut seen, &mut entries);
    entries.sort_by_key(|e| e.name.to_lowercase());
    entries
}

/// Looks for files by name (case-insensitive) in `folder` and up to four levels below it, shallowest match first.
/// Returns `lowercase file name -> full path` for the names that were found.
pub fn find_in_folder(folder: &str, names: &[String]) -> HashMap<String, String> {
    let wanted: HashSet<String> = names.iter().map(|n| n.to_lowercase()).collect();
    let mut found = HashMap::new();
    let mut queue = VecDeque::from([(PathBuf::from(folder), 0u8)]);
    let mut visited = 0usize;
    while let Some((dir, depth)) = queue.pop_front() {
        let Ok(read) = fs::read_dir(&dir) else { continue };
        for entry in read.flatten() {
            visited += 1;
            if visited > 50_000 || found.len() == wanted.len() {
                return found;
            }
            let path = entry.path();
            let name = entry.file_name().to_string_lossy().to_lowercase();
            if wanted.contains(&name) {
                found.entry(name).or_insert_with(|| path.to_string_lossy().into_owned());
            }
            if depth < 4 && path.is_dir() {
                queue.push_back((path, depth + 1));
            }
        }
    }
    found
}

/* ---------- Keeping shortcuts working ---------- */

/// The shell folder that lists every app in the Start menu (`shell:AppsFolder`).
const APPS_FOLDER: &str = "::{4234D49B-0245-4DF3-B780-3893943456E1}";

/// What a `.lnk` file points at. `path` is empty when the shortcut only holds a shell ID list (Store and Start menu apps).
struct LinkInfo {
    path: String,
    dir: String,
    icon: String,
    icon_index: i32,
}

fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

/// Expands `%NAME%` parts, which shortcuts often contain (`%LOCALAPPDATA%\...`).
fn expand_env(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('%') else {
            rest = &rest[start..];
            break;
        };
        let name = &after[..end];
        match std::env::var(name) {
            Ok(value) if !name.is_empty() => out.push_str(&value),
            _ => out.push_str(&rest[start..start + end + 2]),
        }
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

unsafe fn load_link(path: &Path) -> Option<IShellLinkW> {
    let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).ok()?;
    let file: IPersistFile = link.cast().ok()?;
    let path_w = wide(&path.to_string_lossy());
    file.Load(PCWSTR(path_w.as_ptr()), STGM_READ).ok()?;
    Some(link)
}

unsafe fn link_info(link: &IShellLinkW) -> LinkInfo {
    let mut buf = vec![0u16; 2048];
    let path = if link.GetPath(&mut buf, std::ptr::null_mut(), 0).is_ok() { expand_env(&from_wide(&buf)) } else { String::new() };
    buf.fill(0);
    let dir = if link.GetWorkingDirectory(&mut buf).is_ok() { expand_env(&from_wide(&buf)) } else { String::new() };
    buf.fill(0);
    let mut icon_index = 0;
    let icon = if link.GetIconLocation(&mut buf, &mut icon_index).is_ok() { expand_env(&from_wide(&buf)) } else { String::new() };
    LinkInfo { path, dir, icon, icon_index }
}

unsafe fn link_has_arguments(link: &IShellLinkW) -> bool {
    let mut buf = vec![0u16; 2048];
    link.GetArguments(&mut buf).is_ok() && buf[0] != 0
}

fn is_file_system_path(s: &str) -> bool {
    let b = s.as_bytes();
    (b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && b[2] == b'\\') || s.starts_with("\\\\")
}

/// Whether Windows can still find a shell item such as `shell:AppsFolder\<app>`.
unsafe fn shell_item_alive(parsing: &str) -> bool {
    let w = wide(parsing);
    SHCreateItemFromParsingName::<_, _, IShellItem>(PCWSTR(w.as_ptr()), None::<&IBindCtx>).is_ok()
}

/// For a shortcut that only holds an ID list: whether the app or file it names is still there.
unsafe fn id_list_alive(link: &IShellLinkW) -> bool {
    let Ok(pidl) = link.GetIDList() else { return true };
    if pidl.is_null() {
        return true;
    }
    let item = SHCreateItemFromIDList::<IShellItem>(pidl);
    ILFree(Some(pidl));
    let Ok(item) = item else { return false };
    let Ok(raw) = item.GetDisplayName(SIGDN_DESKTOPABSOLUTEPARSING) else { return true };
    let parsing = raw.to_string().unwrap_or_default();
    CoTaskMemFree(Some(raw.0 as *const c_void));
    if parsing.starts_with(APPS_FOLDER) {
        shell_item_alive(&parsing)
    } else if is_file_system_path(&parsing) {
        Path::new(&parsing).exists()
    } else {
        true
    }
}

/// Whether opening `target` would reach something that still exists. Needs COM on the calling thread.
/// When in doubt (a shortcut that cannot be read, say) it answers yes and leaves it to Windows.
unsafe fn alive(target: &str) -> bool {
    if is_web_address(target) {
        return true;
    }
    if target.starts_with("shell:") {
        return shell_item_alive(target);
    }
    let path = Path::new(target);
    if !path.exists() {
        return false;
    }
    if extension_of(path) != "lnk" {
        return true;
    }
    let Some(link) = load_link(path) else { return true };
    let info = link_info(&link);
    if info.path.is_empty() { id_list_alive(&link) } else { Path::new(&info.path).exists() }
}

/// Whether two folder names only differ in their version part, such as `version-93202a…` and `version-a6be0d…`
/// (Roblox), `app-1.2.9` and `app-1.2.10` (Discord and other Squirrel apps) or `Blender 4.2` and `Blender 5.0`.
fn same_app_other_version(a: &str, b: &str) -> bool {
    let a: Vec<char> = a.to_lowercase().chars().collect();
    let b: Vec<char> = b.to_lowercase().chars().collect();
    if a == b {
        return false;
    }
    let common = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let letters = a[..common].iter().filter(|c| c.is_alphabetic()).count();
    let version_like = |rest: &[char]| {
        !rest.is_empty() && rest.iter().any(|c| c.is_ascii_digit()) && rest.iter().all(|c| c.is_ascii_hexdigit() || ".-_+ ".contains(*c))
    };
    letters >= 3 && version_like(&a[common..]) && version_like(&b[common..])
}

/// Some apps keep every version in its own folder and delete the old folder after an update (Roblox puts each one in
/// `Versions\version-…`). For a missing path inside such a folder this finds the same file in the newest folder of
/// the same app, and returns `(old folder, new folder)`.
fn newer_version_of(missing: &Path) -> Option<(PathBuf, PathBuf)> {
    let mut gone = missing;
    for _ in 0..3 {
        let parent = gone.parent()?;
        if !parent.is_dir() {
            gone = parent;
            continue;
        }
        // `gone` is the first part of the path that no longer exists. When that is the file itself, the file was
        // deleted or renamed, which is not a new version. Never search right under a drive root.
        if gone == missing || parent.components().count() < 3 {
            return None;
        }
        let rest = missing.strip_prefix(gone).ok()?;
        let old_name = gone.file_name()?.to_str()?;
        let (_, newest) = fs::read_dir(parent)
            .ok()?
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_dir()))
            .filter(|e| e.file_name().to_str().is_some_and(|n| same_app_other_version(old_name, n)))
            .filter_map(|e| {
                let modified = fs::metadata(e.path().join(rest)).ok()?.modified().ok()?;
                Some((modified, e.path()))
            })
            .max_by_key(|(modified, _)| *modified)?;
        return Some((gone.to_path_buf(), newest));
    }
    None
}

/// `path` with the folder `old` at its start replaced by `new`, if it starts with that folder (ignoring case).
fn swap_folder(path: &str, old: &Path, new: &Path) -> Option<String> {
    let old = old.to_string_lossy();
    let head = path.get(..old.len())?;
    let tail = &path[old.len()..];
    (head.eq_ignore_ascii_case(&old) && (tail.is_empty() || tail.starts_with('\\'))).then(|| format!("{}{tail}", new.display()))
}

/// The Start menu folders (the user's and the shared one), where installers keep their shortcuts up to date.
fn start_menu_dirs() -> Vec<PathBuf> {
    // Testing aid, like `SHORTCUT_LAUNCHER_DESKTOP`.
    if let Some(custom) = std::env::var_os("SHORTCUT_LAUNCHER_STARTMENU") {
        return std::env::split_paths(&custom).filter(|d| d.is_dir()).collect();
    }
    unsafe { [known_folder(&FOLDERID_Programs), known_folder(&FOLDERID_CommonPrograms)] }
        .into_iter()
        .flatten()
        .filter(|d| d.is_dir())
        .collect()
}

fn collect_links(dir: &Path, depth: u8, out: &mut Vec<PathBuf>) {
    let Ok(read) = fs::read_dir(dir) else { return };
    for entry in read.flatten() {
        if out.len() >= 5_000 {
            return;
        }
        let path = entry.path();
        if entry.file_type().is_ok_and(|t| t.is_dir()) {
            if depth > 0 {
                collect_links(&path, depth - 1, out);
            }
        } else if extension_of(&path) == "lnk" {
            out.push(path);
        }
    }
}

fn inside_folder(path: &Path, folder: &str) -> bool {
    !folder.is_empty() && normalize_path(path).starts_with(&format!("{}\\", normalize_path(Path::new(folder))))
}

/// A working shortcut with one of these names in the Start menu or on the desktop, where an app's installer puts
/// its shortcut again after every update. When the program's file name (`exe`) is known, the shortcut has to
/// start a program with that same file name, so an unrelated shortcut that happens to share the name is never used.
/// Files in the shortcuts folder are skipped.
unsafe fn find_working_shortcut(names: &[&str], exe: Option<&str>, folder: &str) -> Option<PathBuf> {
    // The Start menu first: people tidy up their desktop, but rarely their Start menu.
    let mut links = Vec::new();
    for dir in start_menu_dirs() {
        collect_links(&dir, 4, &mut links);
    }
    for dir in desktop_dirs() {
        collect_links(&dir, 0, &mut links);
    }
    links
        .into_iter()
        .filter(|l| {
            let stem = l.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            names.iter().any(|n| !n.trim().is_empty() && n.trim().eq_ignore_ascii_case(stem))
        })
        .filter(|l| !inside_folder(l, folder))
        .find(|l| {
            let Some(link) = load_link(l) else { return false };
            let info = link_info(&link);
            if info.path.is_empty() {
                return exe.is_none() && id_list_alive(&link);
            }
            let starts = Path::new(&info.path).file_name().and_then(|f| f.to_str()).unwrap_or("");
            Path::new(&info.path).exists() && exe.is_none_or(|e| e.eq_ignore_ascii_case(starts))
        })
}

/// The program file name in `shell:AppsFolder\<app id>` when the app id is a path (classic desktop apps).
fn app_id_exe(target: &str) -> Option<&str> {
    let (_, id) = target.split_once('\\')?;
    if !id.contains('\\') {
        return None;
    }
    id.rsplit('\\').next().filter(|f| f.contains('.'))
}

/// Keeps a copy of a shortcut file in `holding_root` before it is overwritten, so a repair can be undone by hand.
fn keep_copy(file: &Path, holding_root: &Path) -> bool {
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let dir = holding_root.join(format!("replaced-{nanos}"));
    let Some(name) = file.file_name() else { return false };
    fs::create_dir_all(&dir).is_ok() && fs::copy(file, dir.join(name)).is_ok()
}

/// One repair attempt for a target that no longer works. Returns the new target (the same one when the shortcut file
/// itself was updated) and a note for the log.
unsafe fn heal_step(target: &str, name: &str, folder: &str, holding_root: &Path) -> Option<(String, String)> {
    if is_web_address(target) {
        return None;
    }
    if target.starts_with("shell:") {
        // The app entry is gone, usually because the app moved to a new folder. Its Start menu shortcut moved along.
        let fresh = find_working_shortcut(&[name], app_id_exe(target), folder)?;
        return Some((fresh.to_string_lossy().into_owned(), "app entry changed, now uses its Start menu shortcut".into()));
    }

    let path = Path::new(target);
    let file_name = path.file_name().and_then(|f| f.to_str()).unwrap_or("");
    let stem = path.file_stem().and_then(|f| f.to_str()).unwrap_or("");

    if !path.exists() {
        // 1. Moved to another place inside the shortcuts folder.
        if !folder.is_empty() && !file_name.is_empty() {
            if let Some(found) = find_in_folder(folder, &[file_name.to_owned()]).into_values().next() {
                if !found.eq_ignore_ascii_case(target) {
                    return Some((found, "found again in the shortcuts folder".into()));
                }
            }
        }
        // 2. The app moved to a new version folder.
        if let Some((old, new)) = newer_version_of(path) {
            let moved = swap_folder(target, &old, &new)?;
            return Some((moved, "the app was updated into a new folder".into()));
        }
        // 3. A shortcut that the app put back on the desktop or in the Start menu.
        if extension_of(path) == "lnk" {
            let fresh = find_working_shortcut(&[stem, name], None, folder)?;
            return Some((fresh.to_string_lossy().into_owned(), "the app created this shortcut again".into()));
        }
        return None;
    }

    if extension_of(path) != "lnk" {
        return None;
    }
    // The shortcut file is there, but what it points at is gone: typically the app updated itself into a new folder.
    let link = load_link(path)?;
    let info = link_info(&link);
    let exe = (!info.path.is_empty()).then(|| Path::new(&info.path).file_name().and_then(|f| f.to_str())).flatten();
    let in_folder = inside_folder(path, folder);

    // 1. The app's installer keeps its own shortcut (desktop or Start menu) up to date: use that one.
    if let Some(fresh) = find_working_shortcut(&[stem, name], exe, folder) {
        if !in_folder {
            return Some((fresh.to_string_lossy().into_owned(), "now uses the app's current shortcut".into()));
        }
        if keep_copy(path, holding_root) && fs::copy(&fresh, path).is_ok() {
            return Some((target.to_owned(), format!("shortcut file updated from {}", fresh.display())));
        }
    }

    // 2. Point the shortcut at the same program in the app's newest version folder.
    if info.path.is_empty() {
        return None;
    }
    let (old, new) = newer_version_of(Path::new(&info.path))?;
    let new_path = swap_folder(&info.path, &old, &new)?;
    if !in_folder {
        // A shortcut outside the shortcuts folder belongs to someone else (an installer, the desktop), so it is left
        // alone and the program is opened directly, unless the shortcut passes arguments that would then be lost.
        return (!link_has_arguments(&link)).then(|| (new_path.clone(), format!("now opens {new_path} directly")));
    }
    if !keep_copy(path, holding_root) {
        return None;
    }
    let new_path_w = wide(&new_path);
    link.SetPath(PCWSTR(new_path_w.as_ptr())).ok()?;
    if let Some(dir) = swap_folder(&info.dir, &old, &new) {
        let dir_w = wide(&dir);
        let _ = link.SetWorkingDirectory(PCWSTR(dir_w.as_ptr()));
    }
    if let Some(icon) = swap_folder(&info.icon, &old, &new) {
        let icon_w = wide(&icon);
        let _ = link.SetIconLocation(PCWSTR(icon_w.as_ptr()), info.icon_index);
    }
    let file: IPersistFile = link.cast().ok()?;
    let target_w = wide(target);
    file.Save(PCWSTR(target_w.as_ptr()), true).ok()?;
    Some((target.to_owned(), format!("shortcut file now points at {new_path}")))
}

#[derive(Serialize)]
pub struct Healed {
    /// What to open now: unchanged when nothing had to be fixed or when the shortcut file itself was updated.
    pub target: String,
    /// Whether it leads to something that exists.
    pub alive: bool,
    /// Whether anything was repaired.
    pub repaired: bool,
    /// What was done, for the log.
    pub note: Option<String>,
}

/// Checks that a shortcut still leads somewhere and repairs it when the app was updated, moved or re-installed.
/// Shortcut files outside the shortcuts folder are never changed; files inside it are backed up before they are.
pub fn heal(target: &str, name: &str, folder: &str, holding_root: &Path) -> Healed {
    unsafe {
        let com_ready = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let mut current = target.to_owned();
        let mut notes = Vec::new();
        let mut ok = alive(&current);
        for _ in 0..3 {
            if ok {
                break;
            }
            let Some((next, note)) = heal_step(&current, name, folder, holding_root) else { break };
            notes.push(note);
            current = next;
            ok = alive(&current);
        }
        if com_ready {
            CoUninitialize();
        }
        Healed { repaired: !notes.is_empty(), target: current, alive: ok, note: (!notes.is_empty()).then(|| notes.join("; ")) }
    }
}

/// The targets that no longer lead anywhere (a missing file, or a shortcut whose program is gone).
pub fn broken_targets(targets: &[String]) -> Vec<String> {
    unsafe {
        let com_ready = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let broken = targets.iter().filter(|t| !alive(t)).cloned().collect();
        if com_ready {
            CoUninitialize();
        }
        broken
    }
}

#[derive(Deserialize)]
pub struct PlaceRequest {
    pub name: String,
    pub target: String,
    pub args: String,
}

#[derive(Serialize)]
pub struct Placed {
    pub to: String,
    /// `created` (new shortcut file), `moved`, `copied`, or `kept` (left as it was).
    pub action: String,
    pub error: Option<String>,
}

fn unique_path(dir: &Path, file_name: &std::ffi::OsStr) -> PathBuf {
    let first = dir.join(file_name);
    if !first.exists() {
        return first;
    }
    let as_path = Path::new(file_name);
    let stem = as_path.file_stem().and_then(|s| s.to_str()).unwrap_or("shortcut");
    let ext = as_path.extension().and_then(|e| e.to_str()).map(|e| format!(".{e}")).unwrap_or_default();
    (2..)
        .map(|n| dir.join(format!("{stem} ({n}){ext}")))
        .find(|candidate| !candidate.exists())
        .unwrap_or(first)
}

/// A file name that Windows accepts, based on what the user called the shortcut.
fn safe_file_stem(name: &str) -> String {
    let cleaned: String = name
        .chars()
        .map(|c| if "<>:\"/\\|?*".contains(c) || c.is_control() { '-' } else { c })
        .collect();
    let trimmed: String = cleaned.trim().trim_matches('.').trim().chars().take(120).collect();
    if trimmed.is_empty() { "Shortcut".into() } else { trimmed }
}

fn is_web_address(target: &str) -> bool {
    target.split_once("://").is_some_and(|(scheme, _)| {
        !scheme.is_empty() && scheme.chars().all(|c| c.is_ascii_alphanumeric() || "+.-".contains(c))
    })
}

/// Writes a `.lnk` file. Start menu and Store apps (`shell:AppsFolder\...`) get a shortcut to that exact app.
unsafe fn write_lnk(path: &Path, target: &str, args: &str) -> Result<(), String> {
    let link: IShellLinkW = CoCreateInstance(&ShellLink, None, CLSCTX_INPROC_SERVER).map_err(|e| e.to_string())?;
    if target.starts_with("shell:") {
        let target_w = wide(target);
        let item: IShellItem =
            SHCreateItemFromParsingName(PCWSTR(target_w.as_ptr()), None::<&IBindCtx>).map_err(|e| e.to_string())?;
        let pidl = SHGetIDListFromObject(&item).map_err(|e| e.to_string())?;
        let result = link.SetIDList(pidl);
        ILFree(Some(pidl));
        result.map_err(|e| e.to_string())?;
    } else {
        let target_w = wide(target);
        link.SetPath(PCWSTR(target_w.as_ptr())).map_err(|e| e.to_string())?;
        if let Some(dir) = Path::new(target).parent().and_then(|p| p.to_str()).filter(|p| !p.is_empty() && Path::new(target).is_file()) {
            let dir_w = wide(dir);
            let _ = link.SetWorkingDirectory(PCWSTR(dir_w.as_ptr()));
        }
        if !args.trim().is_empty() {
            let args_w = wide(args);
            link.SetArguments(PCWSTR(args_w.as_ptr())).map_err(|e| e.to_string())?;
        }
    }
    let file: IPersistFile = link.cast().map_err(|e| e.to_string())?;
    let path_w = wide(&path.to_string_lossy());
    file.Save(PCWSTR(path_w.as_ptr()), true).map_err(|e| e.to_string())
}

fn place_one(item: &PlaceRequest, dest_dir: &Path, dest_norm: &str, desktops: &HashSet<String>) -> Placed {
    let done = |to: String, action: &str| Placed { to, action: action.into(), error: None };
    let failed = |error: String| Placed { to: item.target.clone(), action: "kept".into(), error: Some(error) };
    let target = item.target.as_str();

    if is_web_address(target) {
        let to = unique_path(dest_dir, std::ffi::OsStr::new(&format!("{}.url", safe_file_stem(&item.name))));
        return match fs::write(&to, format!("[InternetShortcut]\r\nURL={target}\r\n")) {
            Ok(()) => done(to.to_string_lossy().into_owned(), "created"),
            Err(e) => failed(e.to_string()),
        };
    }

    let src = Path::new(target);
    let ext = extension_of(src);

    // Anything that already lives in the shortcuts folder is used as it is; it never gets a second shortcut.
    if !target.starts_with("shell:") && normalize_path(src).starts_with(&format!("{dest_norm}\\")) {
        return done(target.to_owned(), "kept");
    }

    if !target.starts_with("shell:") && matches!(ext.as_str(), "lnk" | "url" | "appref-ms") && src.is_file() {
        let parent = src.parent().map(normalize_path).unwrap_or_default();
        let Some(file_name) = src.file_name() else { return failed("Invalid file name".into()) };
        let to = unique_path(dest_dir, file_name);
        let to_text = to.to_string_lossy().into_owned();
        if desktops.contains(&parent) {
            if fs::rename(src, &to).is_ok() {
                return done(to_text, "moved");
            }
            return match fs::copy(src, &to) {
                Ok(_) if fs::remove_file(src).is_ok() => done(to_text, "moved"),
                Ok(_) => done(to_text, "copied"),
                Err(e) => failed(e.to_string()),
            };
        }
        return match fs::copy(src, &to) {
            Ok(_) => done(to_text, "copied"),
            Err(e) => failed(e.to_string()),
        };
    }

    // A desktop app from the Start menu list (its app id is a path, like Roblox's
    // `...\Versions\version-…\RobloxPlayerBeta.exe`) gets a copy of its Start menu shortcut. A link to the app
    // entry itself breaks as soon as the app updates into another folder; a copied shortcut can be repaired
    // from the original, which the app's installer keeps up to date.
    if let Some(exe) = target.starts_with("shell:").then(|| app_id_exe(target)).flatten() {
        let source = unsafe { find_working_shortcut(&[&item.name], Some(exe), &dest_dir.to_string_lossy()) };
        if let Some((source, file_name)) = source.as_ref().and_then(|s| s.file_name().map(|f| (s, f))) {
            let to = unique_path(dest_dir, file_name);
            return match fs::copy(source, &to) {
                Ok(_) => done(to.to_string_lossy().into_owned(), "copied"),
                Err(e) => failed(e.to_string()),
            };
        }
    }

    if !target.starts_with("shell:") && !src.exists() {
        return failed("The target does not exist".into());
    }
    let to = unique_path(dest_dir, std::ffi::OsStr::new(&format!("{}.lnk", safe_file_stem(&item.name))));
    match unsafe { write_lnk(&to, target, &item.args) } {
        Ok(()) => done(to.to_string_lossy().into_owned(), "created"),
        Err(e) => failed(e),
    }
}

#[derive(Serialize, Deserialize, Clone)]
pub struct Trashed {
    pub original: String,
    pub holding: Option<String>,
}

#[derive(Serialize)]
pub struct Restored {
    pub original: String,
    pub to: String,
    pub error: Option<String>,
}

fn move_file(from: &Path, to: &Path) -> std::io::Result<()> {
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to)?;
    fs::remove_file(from)
}

/// Takes shortcut files (`.lnk`, `.url`) that live inside the shortcuts folder out of it and keeps them in
/// `holding_root`, so removing a shortcut in the launcher never destroys anything for good. Everything else
/// (folders, files outside the shortcuts folder, documents) is left exactly where it is.
pub fn trash_shortcut_files(folder: &str, holding_root: &Path, paths: &[String]) -> Vec<Trashed> {
    let dest_norm = normalize_path(Path::new(folder));
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let batch = holding_root.join(nanos.to_string());
    paths
        .iter()
        .map(|original| {
            let src = Path::new(original);
            let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
            let inside = normalize_path(src).starts_with(&format!("{dest_norm}\\"));
            let eligible = inside && src.is_file() && matches!(ext.as_str(), "lnk" | "url" | "appref-ms");
            let holding = if eligible {
                src.file_name().and_then(|name| {
                    fs::create_dir_all(&batch).ok()?;
                    let to = unique_path(&batch, name);
                    move_file(src, &to).ok().map(|_| to.to_string_lossy().into_owned())
                })
            } else {
                None
            };
            Trashed { original: original.clone(), holding }
        })
        .collect()
}

/// Puts files taken out by `trash_shortcut_files` back where they were.
pub fn restore_shortcut_files(items: &[Trashed]) -> Vec<Restored> {
    items
        .iter()
        .filter_map(|item| {
            let holding = Path::new(item.holding.as_ref()?);
            let original = Path::new(&item.original);
            let target = if original.exists() {
                match (original.parent(), original.file_name()) {
                    (Some(dir), Some(name)) => unique_path(dir, name),
                    _ => original.to_path_buf(),
                }
            } else {
                original.to_path_buf()
            };
            if let Some(dir) = target.parent() {
                let _ = fs::create_dir_all(dir);
            }
            let result = move_file(holding, &target);
            if result.is_ok() {
                if let Some(batch) = holding.parent() {
                    let _ = fs::remove_dir(batch);
                }
            }
            Some(Restored {
                original: item.original.clone(),
                to: target.to_string_lossy().into_owned(),
                error: result.err().map(|e| e.to_string()),
            })
        })
        .collect()
}

/// Deletes removed shortcut files that have been kept for more than `days` days.
pub fn purge_removed(holding_root: &Path, days: u64) {
    let Ok(read) = fs::read_dir(holding_root) else { return };
    for batch in read.flatten() {
        let old = batch.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() > days * 86_400);
        if old {
            let _ = fs::remove_dir_all(batch.path());
        }
    }
}

/// Real files that stand for the given shortcuts, so they can be put on the clipboard and pasted in Explorer.
/// Shortcut files (`.lnk`, `.url`) are used as they are; apps, files, folders and websites get a small
/// temporary `.lnk` or `.url`, so that pasting always gives a shortcut and never a copy of the program itself.
pub fn materialize_shortcuts(items: &[PlaceRequest]) -> Vec<String> {
    let root = std::env::temp_dir().join("ShortcutLauncher-clipboard");
    // Tidy up what earlier copies left behind.
    if let Ok(read) = fs::read_dir(&root) {
        for old in read.flatten() {
            let stale = old.metadata().and_then(|m| m.modified()).ok().and_then(|t| t.elapsed().ok()).is_some_and(|age| age.as_secs() > 86_400);
            if stale {
                let _ = fs::remove_dir_all(old.path());
            }
        }
    }
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let dir = root.join(nanos.to_string());
    let _ = fs::create_dir_all(&dir);

    unsafe {
        let com_ready = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let paths = items
            .iter()
            .filter_map(|item| {
                let target = item.target.as_str();
                let src = Path::new(target);
                let ext = src.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
                if !target.starts_with("shell:") && matches!(ext.as_str(), "lnk" | "url") && src.is_file() {
                    return Some(target.to_owned());
                }
                if is_web_address(target) {
                    let to = unique_path(&dir, std::ffi::OsStr::new(&format!("{}.url", safe_file_stem(&item.name))));
                    let content = format!("[InternetShortcut]
URL={target}
");
                    return fs::write(&to, content).ok().map(|_| to.to_string_lossy().into_owned());
                }
                let to = unique_path(&dir, std::ffi::OsStr::new(&format!("{}.lnk", safe_file_stem(&item.name))));
                write_lnk(&to, target, &item.args).ok().map(|_| to.to_string_lossy().into_owned())
            })
            .collect();
        if com_ready {
            CoUninitialize();
        }
        paths
    }
}

/// Puts a copy of each shortcut in one fresh folder (a drag needs all files in the same place).
pub fn stage_for_drag(items: &[PlaceRequest]) -> Result<(PathBuf, Vec<String>), String> {
    let paths = materialize_shortcuts(items);
    let nanos = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0);
    let dir = std::env::temp_dir().join("ShortcutLauncher-clipboard").join(format!("drag-{nanos}"));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let mut names = Vec::new();
    for path in paths {
        let src = Path::new(&path);
        let Some(file) = src.file_name() else { continue };
        let to = unique_path(&dir, file);
        if fs::copy(src, &to).is_ok() {
            if let Some(name) = to.file_name() {
                names.push(name.to_string_lossy().into_owned());
            }
        }
    }
    if names.is_empty() {
        return Err("There is nothing to drag".into());
    }
    Ok((dir, names))
}

/// Makes sure every added item has its shortcut file in `folder`:
/// shortcut files on the desktop are moved there, other shortcut files are copied,
/// and apps, files, folders and websites get a new `.lnk` or `.url`. Nothing is overwritten.
pub fn place_in_folder(folder: &str, items: &[PlaceRequest]) -> Vec<Placed> {
    let dest_dir = PathBuf::from(folder);
    let dest_norm = normalize_path(&dest_dir);
    let desktops: HashSet<String> = desktop_dirs().iter().map(|d| normalize_path(d)).collect();
    if !dest_dir.is_dir() {
        return items
            .iter()
            .map(|i| Placed { to: i.target.clone(), action: "kept".into(), error: Some("The shortcuts folder does not exist".into()) })
            .collect();
    }
    unsafe {
        let com_ready = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let placed = items.iter().map(|i| place_one(i, &dest_dir, &dest_norm, &desktops)).collect();
        if com_ready {
            CoUninitialize();
        }
        placed
    }
}

/// Every app in the Start menu (classic and Store apps) as JSON: [{"Name": "...", "AppID": "..."}].
pub fn start_apps() -> Result<String, String> {
    let script = "[Console]::OutputEncoding=[Text.Encoding]::UTF8; Get-StartApps | Sort-Object Name | ConvertTo-Json -Compress";
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() {
        return Err("Could not read the list of installed apps".into());
    }
    Ok(String::from_utf8_lossy(&output.stdout).trim().to_owned())
}

fn reg(args: &[&str]) -> bool {
    Command::new("reg")
        .args(args)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn autostart_enabled() -> bool {
    reg(&["query", RUN_KEY, "/v", RUN_VALUE])
}

pub fn set_autostart(enabled: bool) -> Result<(), String> {
    let ok = if enabled {
        let exe = std::env::current_exe().map_err(|e| e.to_string())?;
        let value = format!("\"{}\" --hidden", exe.display());
        reg(&["add", RUN_KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", &value, "/f"])
    } else {
        !autostart_enabled() || reg(&["delete", RUN_KEY, "/v", RUN_VALUE, "/f"])
    };
    if ok { Ok(()) } else { Err("Could not update the Windows startup entry".into()) }
}

/// Creates "Shortcut Launcher.lnk" on the user's desktop pointing at this executable.
pub fn create_desktop_shortcut() -> Result<String, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let script = "$d=[Environment]::GetFolderPath('Desktop'); \
        $p=Join-Path $d 'Shortcut Launcher.lnk'; \
        $s=(New-Object -ComObject WScript.Shell).CreateShortcut($p); \
        $s.TargetPath=$env:SL_EXE; \
        $s.WorkingDirectory=Split-Path $env:SL_EXE; \
        $s.IconLocation=$env:SL_EXE + ',0'; \
        $s.Description='Shortcut Launcher'; \
        $s.Save(); \
        [Console]::Out.Write($p)";
    let output = Command::new("powershell")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .env("SL_EXE", &exe)
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| e.to_string())?;
    let path = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    if output.status.success() && Path::new(&path).exists() {
        Ok(path)
    } else {
        Err("Could not create the desktop shortcut".into())
    }
}

#[cfg(test)]
mod experiments {
    use super::*;

    /// `SL_PATHS=a;b SL_OUT=dir cargo test dump_icons -- --ignored --nocapture`
    #[test]
    #[ignore]
    fn dump_icons() {
        let out = PathBuf::from(std::env::var("SL_OUT").expect("SL_OUT"));
        fs::create_dir_all(&out).unwrap();
        for (n, path) in std::env::var("SL_PATHS").expect("SL_PATHS").split(';').enumerate() {
            for (label, size, flags) in [
                ("s64", 64, SIIGBF_ICONONLY),
                ("s256", 256, SIIGBF_ICONONLY),
            ] {
                unsafe {
                    let _ = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
                    if let Some((px, w, h)) = icon_pixels(path, size, flags) {
                        let file = fs::File::create(out.join(format!("{n}_{label}.png"))).unwrap();
                        let mut enc = png::Encoder::new(file, w as u32, h as u32);
                        enc.set_color(png::ColorType::Rgba);
                        enc.set_depth(png::BitDepth::Eight);
                        enc.write_header().unwrap().write_image_data(&px).unwrap();
                        println!("{n} {label}: {w}x{h} {path}");
                    } else {
                        println!("{n} {label}: FAILED {path}");
                    }
                }
            }
        }
    }
}
