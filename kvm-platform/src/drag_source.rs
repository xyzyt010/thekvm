//! Windows drag-source introspection for the drag bridge driver side.
//!
//! When the user drags a file in Explorer and crosses the screen edge
//! with the button held, the driver needs the dragged files without
//! asking Explorer itself (its OLE loop is mid-drag on this desktop).
//! Two read-only queries answer it (both verified live by probe):
//! - UI Automation: the Explorer window under the cursor and its
//!   selected `ListItem` names (`SelectionItemPattern`).
//! - Shell COM (`Shell.Application` → `Windows()`): that window's
//!   `LocationURL`, i.e. the folder the names live in.
//!
//! Every failure (no Explorer window, no selection, another session,
//! elevated Explorer blocking medium-integrity reads) yields `None`:
//! initiation then simply never starts and the drive behaves exactly
//! as before the bridge existed. Nothing here mutates the source UI.

use std::path::PathBuf;

/// Selected files of the Explorer window containing physical screen
/// point `(x, y)`, as full paths. `None` when the point is not over an
/// Explorer window with a readable selection.
pub fn explorer_selection_at(x: i32, y: i32) -> Option<Vec<PathBuf>> {
    init_com_once();
    let automation = create_automation()?;
    let (window_el, hwnd) = explorer_window_at(&automation, x, y)?;
    let names = selected_item_names(&automation, &window_el)?;
    if names.is_empty() {
        return None;
    }
    let folder = shell_folder_for_hwnd(hwnd as isize)?;
    let mut paths = Vec::with_capacity(names.len());
    for name in names {
        if name.is_empty() || name.contains('/') || name.contains('\\') {
            return None;
        }
        let path = folder.join(&name);
        if !path.is_file() {
            return None;
        }
        paths.push(path);
    }
    Some(paths)
}

fn init_com_once() {
    static ONCE: std::sync::Once = std::sync::Once::new();
    ONCE.call_once(|| {
        use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};
        // RPC_E_CHANGED_MODE / S_FALSE on re-init are fine; the apartment
        // reference is intentionally never released (daemon-lifetime
        // process, and OLE drag loops share the requirement).
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    });
}

fn create_automation() -> Option<windows::Win32::UI::Accessibility::IUIAutomation> {
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    unsafe {
        CoCreateInstance(
            &windows::Win32::UI::Accessibility::CUIAutomation,
            None,
            CLSCTX_INPROC_SERVER,
        )
        .ok()
    }
}

/// The Explorer top-level window containing physical point `(x, y)`
/// (smallest containing window wins when Explorer windows overlap),
/// with its native HWND (as isize for Shell matching). Parent-walking
/// from `ElementFromPoint` proved unreliable on Win11's scroll-view
/// tree (Parent scope returned not-found for pane elements), so the
/// window is found directly: enumerate top-level Explorer windows
/// and test bounding rectangles — the shape the live probes proved.
fn explorer_window_at(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    x: i32,
    y: i32,
) -> Option<(
    windows::Win32::UI::Accessibility::IUIAutomationElement,
    isize,
)> {
    use windows::Win32::UI::Accessibility::TreeScope_Children;
    let root = unsafe { automation.GetRootElement().ok()? };
    let cond = unsafe { automation.CreateTrueCondition().ok()? };
    let tops = unsafe { root.FindAll(TreeScope_Children, &cond).ok()? };
    let count = unsafe { tops.Length().ok()? };
    let mut best: Option<(i64, windows::Win32::UI::Accessibility::IUIAutomationElement, isize)> =
        None;
    for index in 0..count.min(256) {
        let Ok(el) = (unsafe { tops.GetElement(index) }) else {
            continue;
        };
        let Ok(class) = (unsafe { el.CurrentClassName() }) else {
            continue;
        };
        let class = class.to_string();
        if class != "CabinetWClass" && class != "ExploreWClass" {
            continue;
        }
        let Ok(rect) = (unsafe { el.CurrentBoundingRectangle() }) else {
            continue;
        };
        if x < rect.left || x > rect.right || y < rect.top || y > rect.bottom {
            continue;
        }
        let area = i64::from(rect.right - rect.left) * i64::from(rect.bottom - rect.top);
        if best.as_ref().is_none_or(|(a, _, _)| area < *a) {
            let Ok(hwnd) = (unsafe { el.CurrentNativeWindowHandle() }) else {
                continue;
            };
            best = Some((area, el, hwnd.0 as isize));
        }
    }
    best.map(|(_, el, hwnd)| (el, hwnd))
}

/// Names of selected ListItems in an Explorer window element.
fn selected_item_names(
    automation: &windows::Win32::UI::Accessibility::IUIAutomation,
    window: &windows::Win32::UI::Accessibility::IUIAutomationElement,
) -> Option<Vec<String>> {
    use windows::Win32::UI::Accessibility::{
        TreeScope_Descendants, IUIAutomationSelectionItemPattern, UIA_ListItemControlTypeId,
        UIA_SelectionItemPatternId,
    };
    let cond = unsafe { automation.CreateTrueCondition().ok()? };
    let all = unsafe { window.FindAll(TreeScope_Descendants, &cond).ok()? };
    let count = unsafe { all.Length().ok()? };
    let mut names = Vec::new();
    // Bound the walk: a huge folder must not turn the query into a
    // project (selection readout happens on the drive task).
    for index in 0..count.min(4096) {
        let Ok(element) = (unsafe { all.GetElement(index) }) else {
            continue;
        };
        let Ok(control_type) = (unsafe { element.CurrentControlType() }) else {
            continue;
        };
        if control_type != UIA_ListItemControlTypeId {
            continue;
        }
        let Ok(pattern) = (unsafe {
            element.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                UIA_SelectionItemPatternId,
            )
        }) else {
            continue;
        };
        let selected = unsafe { pattern.CurrentIsSelected() }.ok()?;
        if selected.0 == 0 {
            continue;
        }
        let name = unsafe { element.CurrentName().ok()? }.to_string();
        names.push(name);
    }
    Some(names)
}

// ---- Shell COM: folder path for a window HWND -------------------------

/// `CLSID_ShellApplication` ({13709620-C279-11CE-A49E-444553540000}):
/// the windows crate binds no constant for it.
const CLSID_SHELL_APPLICATION: windows::core::GUID =
    windows::core::GUID::from_u128(0x13709620_c279_11ce_a49e_444553540000);

fn shell_folder_for_hwnd(hwnd: isize) -> Option<PathBuf> {
    use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
    let shell: windows::Win32::System::Com::IDispatch = unsafe {
        CoCreateInstance(&CLSID_SHELL_APPLICATION, None, CLSCTX_INPROC_SERVER).ok()?
    };
    let windows_variant = dispatch_get(&shell, "Windows")?;
    let windows_dispatch = variant_to_dispatch(&windows_variant)?;
    let count = dispatch_get_i32(&windows_dispatch, "Count")?;
    for index in 0..count {
        let Some(win) = dispatch_call(&windows_dispatch, "Item", &[windows_core::VARIANT::from(index)])
        else {
            continue;
        };
        let Some(win) = variant_to_dispatch(&win) else {
            continue;
        };
        let Some(win_hwnd) = dispatch_get_i32(&win, "HWND") else {
            continue;
        };
        if win_hwnd as isize != hwnd {
            continue;
        }
        let url = dispatch_get_string(&win, "LocationURL")?;
        return url_to_path(&url);
    }
    None
}

fn variant_to_dispatch(
    value: &windows_core::VARIANT,
) -> Option<windows::Win32::System::Com::IDispatch> {
    use windows::Win32::System::Com::IDispatch;
    use windows_core::Interface as _;
    // VT_DISPATCH needs the raw slot: windows-core's IUnknown TryFrom
    // only accepts VT_UNKNOWN. pdispVal and punkVal share the union.
    let raw = value.as_raw();
    let ptr = unsafe { raw.Anonymous.Anonymous.Anonymous.pdispVal };
    if ptr.is_null() {
        return None;
    }
    Some(unsafe { IDispatch::from_raw(ptr) })
}

fn dispatch_id(
    dispatch: &windows::Win32::System::Com::IDispatch,
    name: &str,
) -> Option<i32> {
    let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
    let names = [windows_core::PCWSTR(wide.as_ptr())];
    let mut dispid = 0i32;
    // IID_NULL, not a null pointer: some Shell objects dereference riid.
    let riid = windows::core::GUID::zeroed();
    unsafe {
        dispatch
            .GetIDsOfNames(&riid, names.as_ptr(), 1, 0, &mut dispid)
            .ok()?;
    }
    Some(dispid)
}

fn dispatch_invoke(
    dispatch: &windows::Win32::System::Com::IDispatch,
    name: &str,
    flags: windows::Win32::System::Com::DISPATCH_FLAGS,
    args: &[windows_core::VARIANT],
) -> Option<windows_core::VARIANT> {
    use windows::Win32::System::Com::DISPPARAMS;
    let dispid = dispatch_id(dispatch, name)?;
    // COM passes arguments in reverse order (last parameter first).
    let mut reversed: Vec<windows_core::VARIANT> = args.iter().rev().cloned().collect();
    let params = DISPPARAMS {
        rgvarg: if reversed.is_empty() {
            std::ptr::null_mut()
        } else {
            reversed.as_mut_ptr()
        },
        rgdispidNamedArgs: std::ptr::null_mut(),
        cArgs: args.len() as u32,
        cNamedArgs: 0,
    };
    let mut result = windows_core::VARIANT::new();
    let mut excep = windows::Win32::System::Com::EXCEPINFO::default();
    let riid = windows::core::GUID::zeroed();
    let hr = unsafe {
        dispatch.Invoke(
            dispid,
            &riid,
            0,
            flags,
            &params,
            Some(&mut result),
            Some(&mut excep),
            None,
        )
    };
    hr.ok()?;
    Some(result)
}

fn dispatch_get(
    dispatch: &windows::Win32::System::Com::IDispatch,
    name: &str,
) -> Option<windows_core::VARIANT> {
    use windows::Win32::System::Com::{DISPATCH_METHOD, DISPATCH_PROPERTYGET};
    // Shell surfaces several "property" members (Windows, HWND) as
    // methods in its type library: DISP_E_MEMBERNOTFOUND on a bare
    // PROPERTYGET proves it live. Combined flags are the late-binding
    // shape VBScript uses and Shell accepts.
    dispatch_invoke(dispatch, name, DISPATCH_PROPERTYGET | DISPATCH_METHOD, &[])
}

fn dispatch_get_i32(
    dispatch: &windows::Win32::System::Com::IDispatch,
    name: &str,
) -> Option<i32> {
    let value = dispatch_get(dispatch, name)?;
    i32::try_from(&value).ok()
}

fn dispatch_get_string(
    dispatch: &windows::Win32::System::Com::IDispatch,
    name: &str,
) -> Option<String> {
    let value = dispatch_get(dispatch, name)?;
    let text = windows::core::BSTR::try_from(&value).ok()?;
    Some(text.to_string())
}

fn dispatch_call(
    dispatch: &windows::Win32::System::Com::IDispatch,
    name: &str,
    args: &[windows_core::VARIANT],
) -> Option<windows_core::VARIANT> {
    use windows::Win32::System::Com::DISPATCH_METHOD;
    dispatch_invoke(dispatch, name, DISPATCH_METHOD, args)
}

/// `file:///C:/a%20b` -> `C:\a b`. Only plain local file URLs qualify;
/// anything else refuses (fail closed, like the bridge staging).
pub fn url_to_path(url: &str) -> Option<PathBuf> {
    let rest = url.strip_prefix("file:///")?;
    if rest.is_empty() || rest.contains('\\') {
        return None;
    }
    let mut out = String::with_capacity(rest.len());
    let bytes = rest.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' if i + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[i + 1..i + 3]).ok()?;
                let byte = u8::from_str_radix(hex, 16).ok()?;
                out.push(byte as char);
                i += 3;
            }
            b'/' => {
                out.push('\\');
                i += 1;
            }
            other => {
                // Copy one UTF-8 char verbatim.
                let ch_len = utf8_len(other);
                out.push_str(std::str::from_utf8(&bytes[i..i + ch_len]).ok()?);
                i += ch_len;
            }
        }
    }
    // file:///C:/... -> "C:\..." (the drive colon rides inside `rest`).
    Some(PathBuf::from(out))
}

fn utf8_len(lead: u8) -> usize {
    if lead < 0x80 {
        1
    } else if lead >= 0xF0 {
        4
    } else if lead >= 0xE0 {
        3
    } else {
        2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn file_url_converts_to_local_path() {
        assert_eq!(
            url_to_path("file:///C:/Users/x/My%20Docs"),
            Some(PathBuf::from(r"C:\Users\x\My Docs"))
        );
        assert_eq!(
            url_to_path("file:///D:/a.txt"),
            Some(PathBuf::from(r"D:\a.txt"))
        );
        // Non-file or malformed URLs refuse.
        assert_eq!(url_to_path("https://example.com/x"), None);
        assert_eq!(url_to_path("file:///"), None);
        assert_eq!(url_to_path(""), None);
    }

    /// Live probe (manual): opens Explorer on a temp folder, selects a
    /// file through UIA, then reads it back through the same query the
    /// driver uses. Run explicitly:
    /// `cargo test -p kvm-platform drag_source -- --ignored --nocapture`
    #[test]
    #[ignore = "live Explorer/UIA probe; run explicitly on an interactive desktop"]
    fn live_explorer_selection_readback() {
        let dir = std::env::temp_dir().join(format!("thekvm-dsrc-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("probe-drag.txt");
        std::fs::write(&file, b"probe").unwrap();

        // explorer.exe exits nonzero after handing off to the shell;
        // spawn-and-forget is the verified shape (probe scripts).
        let _ = std::process::Command::new("explorer.exe")
            .arg(dir.to_string_lossy().as_ref())
            .spawn()
            .unwrap();
        std::thread::sleep(std::time::Duration::from_secs(3));

        init_com_once();
        let automation = create_automation().expect("IUIAutomation");
        // Find the Explorer window and its rect via UIA, select the
        // probe file, then query at the window centre.
        use windows::Win32::UI::Accessibility::{
            TreeScope_Children, IUIAutomationSelectionItemPattern, UIA_ClassNamePropertyId,
            UIA_SelectionItemPatternId,
        };
        // Explorer window/item readiness is racy: retry the whole
        // locate -> select -> read-back cycle until it settles.
        let mut read_back: Option<Vec<PathBuf>> = None;
        for _attempt in 0..20 {
            let root_el = unsafe { automation.GetRootElement() }.unwrap();
            let class_value =
                windows_core::VARIANT::from(windows_core::BSTR::from("CabinetWClass"));
            let class_cond = unsafe {
                automation.CreatePropertyCondition(UIA_ClassNamePropertyId, &class_value)
            }
            .unwrap();
            let wins = unsafe {
                root_el.FindAll(TreeScope_Children, &class_cond)
            }
            .unwrap();
            let mut found: Option<(i32, i32)> = None;
            let count = unsafe { wins.Length() }.unwrap();
            'outer: for wi in 0..count {
                let win = unsafe { wins.GetElement(wi) }.unwrap();
                let items_cond = unsafe { automation.CreateTrueCondition() }.unwrap();
                let Ok(items) = (unsafe {
                    win.FindAll(
                        windows::Win32::UI::Accessibility::TreeScope_Descendants,
                        &items_cond,
                    )
                }) else {
                    continue;
                };
                let Ok(n) = (unsafe { items.Length() }) else {
                    continue;
                };
                for ii in 0..n.min(4096) {
                    let Ok(item) = (unsafe { items.GetElement(ii) }) else {
                        continue;
                    };
                    let Ok(name) = (unsafe { item.CurrentName() }) else {
                        continue;
                    };
                    if name.to_string() != "probe-drag.txt" {
                        continue;
                    }
                    let Ok(pattern) = (unsafe {
                        item.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(
                            UIA_SelectionItemPatternId,
                        )
                    }) else {
                        continue;
                    };
                    let _ = unsafe { pattern.Select() };
                    let Ok(rect) = (unsafe { item.CurrentBoundingRectangle() }) else {
                        continue;
                    };
                    found = Some(((rect.left + rect.right) / 2, (rect.top + rect.bottom) / 2));
                    break 'outer;
                }
            }
            if let Some((cx, cy)) = found {
                std::thread::sleep(std::time::Duration::from_millis(400));
                if let Some(paths) = explorer_selection_at(cx, cy) {
                    read_back = Some(paths);
                    break;
                }
            }
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        let paths = read_back.expect("selection read back within retries");
        // LocationURL spells the long path; temp_dir may spell 8.3.
        assert_eq!(paths.len(), 1);
        assert_eq!(paths[0].file_name().unwrap(), "probe-drag.txt");
        let leaf = dir.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            paths[0]
                .parent()
                .is_some_and(|p| p.file_name().is_some_and(|n| n.to_string_lossy() == leaf)),
            "parent leaf mismatch: {paths:?}"
        );

        // Close the probe window through UIA window pattern if present.
        let _ = std::fs::remove_dir_all(&dir);
    }
}
