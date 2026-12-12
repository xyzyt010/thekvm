//! Physical display enumeration (multi-monitor recognition, phase 1).
//!
//! Detects every monitor attached to THIS computer with its OS setup
//! orientation (signed virtual-screen origin), logical size, DPI scale
//! and a stable OS key (`\\.\DISPLAY1`, `DP-1`, …). Phase 1 is
//! detection + plumbing only: the results are logged and published in
//! the geometry sidecar next to the primary dims. Routing still models
//! one logical screen per machine (phase 2 teaches the router that
//! some edges are internal OS seams between a machine's own monitors).
//!
//! Empty means "cannot enumerate here" (Wayland without xrandr,
//! headless daemon without a session, exotic platforms) — callers fall
//! back to the legacy single-rect geometry exactly as before.

/// One physical monitor in LOGICAL (DPI-divided) virtual-screen coords.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorInfo {
    /// Stable OS device/output name (wire-safe identity, never numeric).
    pub key: String,
    /// Top-left in the virtual desktop (signed; negative left/above).
    pub origin_x: i32,
    pub origin_y: i32,
    pub width: u32,
    pub height: u32,
    pub primary: bool,
    /// Effective DPI scale (1.0 = 96dpi).
    pub scale: f32,
}

impl MonitorInfo {
    fn contains(&self, x: i32, y: i32) -> bool {
        x >= self.origin_x
            && y >= self.origin_y
            && x < self.origin_x + self.width as i32
            && y < self.origin_y + self.height as i32
    }
}

/// Enumerate displays sorted by (origin_y, origin_x, key). Empty when
/// enumeration is unavailable on this platform/session.
pub fn enumerate_displays() -> Vec<MonitorInfo> {
    let mut displays = enumerate_displays_inner();
    displays.sort_by(|a, b| {
        (a.origin_y, a.origin_x, &a.key).cmp(&(b.origin_y, b.origin_x, &b.key))
    });
    displays
}

/// The monitor containing a signed virtual-screen point, if any.
pub fn monitor_at(displays: &[MonitorInfo], x: i32, y: i32) -> Option<&MonitorInfo> {
    displays.iter().find(|m| m.contains(x, y))
}

/// Signed virtual-screen cursor position (negative origins preserved,
/// unlike the legacy unsigned `current_cursor_position`).
pub fn current_cursor_position_signed() -> Option<(i32, i32)> {
    current_cursor_position_signed_inner()
}

#[cfg(target_os = "windows")]
fn enumerate_displays_inner() -> Vec<MonitorInfo> {
    use windows::Win32::Foundation::{BOOL, LPARAM, RECT};
    use windows::Win32::Graphics::Gdi::{
        EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    };
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

    extern "system" fn collect(
        monitor: HMONITOR,
        _dc: HDC,
        _rect: *mut RECT,
        param: LPARAM,
    ) -> BOOL {
        unsafe {
            let list = &mut *(param.0 as *mut Vec<HMONITOR>);
            list.push(monitor);
        }
        BOOL(1)
    }

    let mut monitors: Vec<HMONITOR> = Vec::new();
    let ok = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut monitors as *mut Vec<HMONITOR> as isize),
        )
    };
    if !ok.as_bool() {
        return Vec::new();
    }
    let mut out = Vec::new();
    for monitor in monitors {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        let fetched = unsafe {
            GetMonitorInfoW(
                monitor,
                &mut info as *mut MONITORINFOEXW as *mut MONITORINFO,
            )
        };
        if !fetched.as_bool() {
            continue;
        }
        let rect = info.monitorInfo.rcMonitor;
        let phys_w = (rect.right - rect.left).max(0) as f32;
        let phys_h = (rect.bottom - rect.top).max(0) as f32;
        let (mut dpi_x, mut dpi_y) = (0u32, 0u32);
        let _ = unsafe {
            GetDpiForMonitor(
                monitor,
                MDT_EFFECTIVE_DPI,
                &mut dpi_x as *mut u32,
                &mut dpi_y as *mut u32,
            )
        };
        let scale = if dpi_x > 0 {
            dpi_x as f32 / 96.0
        } else {
            1.0
        }
        .max(0.25);
        let key: String = info
            .szDevice
            .iter()
            .take_while(|&&c| c != 0)
            .filter_map(|&c| char::from_u32(c as u32))
            .collect();
        out.push(MonitorInfo {
            key: if key.is_empty() {
                "DISPLAY".to_string()
            } else {
                key
            },
            origin_x: (rect.left as f32 / scale).round() as i32,
            origin_y: (rect.top as f32 / scale).round() as i32,
            width: (phys_w / scale).round().max(1.0) as u32,
            height: (phys_h / scale).round().max(1.0) as u32,
            primary: info.monitorInfo.dwFlags & 1 != 0, // MONITORINFOF_PRIMARY
            scale,
        });
    }
    out
}

#[cfg(target_os = "windows")]
fn current_cursor_position_signed_inner() -> Option<(i32, i32)> {
    use windows::Win32::Foundation::POINT;
    use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
    let mut point = POINT::default();
    unsafe { GetCursorPos(&mut point).ok()? };
    Some((point.x, point.y))
}

#[cfg(target_os = "linux")]
fn enumerate_displays_inner() -> Vec<MonitorInfo> {
    // xrandr is the pragmatic phase-1 source on X11 (present on Mint's
    // default stack next to the X server this backend already needs).
    // Wayland sessions have no xrandr output -> empty -> legacy path.
    let output = match std::process::Command::new("xrandr")
        .args(["--query"])
        .output()
    {
        Ok(output) if output.status.success() => output,
        _ => return Vec::new(),
    };
    parse_xrandr_output(&String::from_utf8_lossy(&output.stdout))
}

/// Parse `xrandr --query` output. Pure for tests. Lines look like:
/// `DP-1 connected primary 1920x1080+0+0 (normal) …` or
/// `HDMI-1 connected 1366x768+1920+0 …`; geometry is WxH+X+Y with
/// signed offsets. Disconnected outputs have no geometry and skip.
fn parse_xrandr_output(text: &str) -> Vec<MonitorInfo> {
    let mut out = Vec::new();
    for line in text.lines() {
        let mut fields = line.split_whitespace();
        let Some(key) = fields.next() else { continue };
        let mut tokens = fields.peekable();
        // Output lines start at column 0; screen summary lines start
        // with "Screen". Connected/disconnected is the second token.
        let state = tokens.next().unwrap_or("");
        if state != "connected" {
            continue;
        }
        let mut primary = false;
        let mut geometry: Option<(u32, u32, i32, i32)> = None;
        for tok in tokens {
            if tok == "primary" {
                primary = true;
                continue;
            }
            if geometry.is_none() {
                geometry = parse_geometry_token(tok);
            }
        }
        if let Some((width, height, origin_x, origin_y)) = geometry {
            out.push(MonitorInfo {
                key: key.to_string(),
                origin_x,
                origin_y,
                width,
                height,
                primary,
                scale: 1.0,
            });
        }
    }
    out
}

/// Parse one `WxH+X+Y` geometry token (offsets signed: `1920x1080-1920+0`).
fn parse_geometry_token(tok: &str) -> Option<(u32, u32, i32, i32)> {
    let (w_s, rest) = tok.split_once('x')?;
    let width: u32 = w_s.parse().ok()?;
    let h_end = rest.find(['+', '-'])?;
    let height: u32 = rest[..h_end].parse().ok()?;
    let offs = &rest[h_end..];
    // offs is like "+1920+0" or "-1920+0": split at the second sign.
    let sign2 = offs[1..].find(['+', '-']).map(|i| i + 1)?;
    let origin_x: i32 = offs[..sign2].parse().ok()?;
    let origin_y: i32 = offs[sign2..].parse().ok()?;
    Some((width, height, origin_x, origin_y))
}

#[cfg(target_os = "linux")]
fn current_cursor_position_signed_inner() -> Option<(i32, i32)> {
    use x11rb::connection::Connection;
    use x11rb::protocol::xproto::{ConnectionExt, QueryPointerReply};
    let (connection, screen_num) = x11rb::connect(None).ok()?;
    let root = connection.setup().roots[screen_num].root;
    let reply = connection.query_pointer(root).ok()?.reply().ok()?;
    let QueryPointerReply { win_x, win_y, .. } = reply;
    Some((i32::from(win_x), i32::from(win_y)))
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn enumerate_displays_inner() -> Vec<MonitorInfo> {
    Vec::new()
}

#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn current_cursor_position_signed_inner() -> Option<(i32, i32)> {
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(target_os = "linux")]
    #[test]
    fn xrandr_parser_reads_connected_outputs() {
        let text = "\
Screen 0: minimum 320 x 200, current 3286 x 1080, maximum 16384 x 16384
eDP-1 connected primary 1920x1080+0+0 (normal left inverted right x axis y axis) 309mm x 174mm
DP-1 connected 1366x768+1920+0 (normal left inverted right x axis y axis) 344mm x 193mm
DP-2 connected 1920x1080-1920+0 (normal left inverted right x axis y axis) 510mm x 287mm
HDMI-1 disconnected (normal left inverted right x axis y axis)
";
        let displays = parse_xrandr_output(text);
        assert_eq!(displays.len(), 3);
        assert_eq!(displays[0].key, "eDP-1");
        assert!(displays[0].primary);
        assert_eq!((displays[0].origin_x, displays[0].origin_y), (0, 0));
        assert_eq!((displays[1].width, displays[1].origin_x), (1366, 1920));
        assert_eq!(displays[2].key, "DP-2");
        assert_eq!(displays[2].origin_x, -1920);
    }

    #[test]
    fn monitor_at_uses_signed_origins() {
        let displays = vec![
            MonitorInfo {
                key: "LEFT".into(),
                origin_x: -1920,
                origin_y: 0,
                width: 1920,
                height: 1080,
                primary: false,
                scale: 1.0,
            },
            MonitorInfo {
                key: "MAIN".into(),
                origin_x: 0,
                origin_y: 0,
                width: 1920,
                height: 1080,
                primary: true,
                scale: 1.0,
            },
        ];
        assert_eq!(
            monitor_at(&displays, -5, 100).map(|m| m.key.as_str()),
            Some("LEFT")
        );
        assert_eq!(
            monitor_at(&displays, 5, 100).map(|m| m.key.as_str()),
            Some("MAIN")
        );
        assert_eq!(monitor_at(&displays, 5000, 100), None);
    }
}
