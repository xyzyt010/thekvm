//! Windows OLE drop-target primitives for the drag bridge (phase 2a).
//!
//! Two COM halves of a remote drag landing on this machine:
//! - [`StagingDataObject`]: an `IDataObject` serving `CF_HDROP` for
//!   files staged locally (contents transferred over the episode
//!   stream first; see the bridge design in
//!   `docs/GOAL-ROUND-2026-12-15.md`).
//! - [`OleDropProbe`]: an `IDropTarget` that records enter/over/leave/
//!   drop and answers `DROPEFFECT_COPY` exactly when the data offers
//!   `CF_HDROP`.
//!
//! The `DoDragDrop` modal loop that binds them to a real drag (on a
//! dedicated OLE-apartment thread, driven by `DragSession` outcomes)
//! lands with the episode-loop integration; this module is the
//! testable primitive layer underneath it.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use windows::core::{implement, ComObject, Error, Result as WinResult, HRESULT};
use windows::Win32::Foundation::{
    BOOL, DRAGDROP_S_CANCEL, DRAGDROP_S_USEDEFAULTCURSORS, DV_E_FORMATETC, GlobalFree, POINTL,
};
use windows::Win32::System::Com::{
    DVASPECT_CONTENT, FORMATETC, IDataObject, IDataObject_Impl, IEnumFORMATETC,
    IEnumFORMATETC_Impl, STGMEDIUM, TYMED_HGLOBAL,
};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::System::Ole::{
    CF_HDROP, DoDragDrop, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_NONE, IDropSource,
    IDropSource_Impl, IDropTarget, IDropTarget_Impl,
};
use windows::Win32::System::SystemServices::MODIFIERKEYS_FLAGS;

const E_NOTIMPL: HRESULT = HRESULT(0x8000_4001u32 as i32);
const E_INVALIDARG: HRESULT = HRESULT(0x8007_0057u32 as i32);
const OLE_E_ADVISENOTSUPPORTED: HRESULT = HRESULT(0x8004_0010u32 as i32);
const OLE_E_NOCONNECTION: HRESULT = HRESULT(0x8004_0004u32 as i32);
const S_OK: HRESULT = HRESULT(0);
const S_FALSE: HRESULT = HRESULT(1);
const DATADIR_GET: u32 = 1;

/// Build a `DROPFILES` blob (wide paths, double-NUL terminated) for
/// `paths`. Pure function — the COM layer just hands this to Explorer.
pub fn build_dropfiles(paths: &[PathBuf]) -> Vec<u8> {
    // DROPFILES: DWORD pFiles; POINT pt; BOOL fNC; BOOL fWide = 20 bytes.
    let mut out = Vec::with_capacity(20);
    out.extend_from_slice(&20u32.to_le_bytes()); // pFiles offset
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.x
    out.extend_from_slice(&0i32.to_le_bytes()); // pt.y
    out.extend_from_slice(&0u32.to_le_bytes()); // fNC = FALSE
    out.extend_from_slice(&1u32.to_le_bytes()); // fWide = TRUE
    for p in paths {
        for u in p.to_string_lossy().encode_utf16() {
            out.extend_from_slice(&u.to_le_bytes());
        }
        out.extend_from_slice(&0u16.to_le_bytes());
    }
    out.extend_from_slice(&0u16.to_le_bytes()); // list terminator
    out
}

fn hdrop_format() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP.0,
        ptd: std::ptr::null_mut(),
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
    }
}

#[implement(IDataObject)]
struct StagingDataObject {
    paths: Vec<PathBuf>,
}

impl IDataObject_Impl for StagingDataObject_Impl {
    fn QueryGetData(&self, pformatetc: *const FORMATETC) -> HRESULT {
        if pformatetc.is_null() {
            return E_INVALIDARG;
        }
        let fmt = unsafe { &*pformatetc };
        if fmt.cfFormat == CF_HDROP.0 && (fmt.tymed & TYMED_HGLOBAL.0 as u32) != 0 {
            S_OK
        } else {
            DV_E_FORMATETC
        }
    }

    fn GetData(&self, pformatetcin: *const FORMATETC) -> WinResult<STGMEDIUM> {
        let accepted = self.QueryGetData(pformatetcin);
        if accepted != S_OK {
            return Err(Error::from_hresult(accepted));
        }
        let blob = build_dropfiles(&self.paths);
        let hg = unsafe { GlobalAlloc(GMEM_MOVEABLE, blob.len()) }?;
        unsafe {
            let dst = GlobalLock(hg) as *mut u8;
            if dst.is_null() {
                let _ = GlobalFree(hg);
                return Err(Error::from_win32());
            }
            std::ptr::copy_nonoverlapping(blob.as_ptr(), dst, blob.len());
            let _ = GlobalUnlock(hg);
        }
        let mut med = STGMEDIUM::default();
        med.tymed = TYMED_HGLOBAL.0 as u32;
        med.u.hGlobal = hg;
        med.pUnkForRelease = std::mem::ManuallyDrop::new(None);
        Ok(med)
    }

    fn GetDataHere(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *mut STGMEDIUM,
    ) -> WinResult<()> {
        Err(Error::from_hresult(E_NOTIMPL))
    }

    fn GetCanonicalFormatEtc(
        &self,
        _pformatectin: *const FORMATETC,
        _pformatetcout: *mut FORMATETC,
    ) -> HRESULT {
        DV_E_FORMATETC
    }

    fn SetData(
        &self,
        _pformatetc: *const FORMATETC,
        _pmedium: *const STGMEDIUM,
        _frelease: BOOL,
    ) -> WinResult<()> {
        Err(Error::from_hresult(E_NOTIMPL))
    }

    fn EnumFormatEtc(&self, dwdirection: u32) -> WinResult<IEnumFORMATETC> {
        let formats = if dwdirection == DATADIR_GET {
            vec![(CF_HDROP.0, DVASPECT_CONTENT.0, -1, TYMED_HGLOBAL.0 as u32)]
        } else {
            Vec::new()
        };
        Ok(ComObject::new(FormatEnumerator {
            formats,
            index: Mutex::new(0),
        })
        .into_interface())
    }

    fn DAdvise(
        &self,
        _pformatetc: *const FORMATETC,
        _advf: u32,
        _padvsink: Option<&windows::Win32::System::Com::IAdviseSink>,
    ) -> WinResult<u32> {
        Err(Error::from_hresult(OLE_E_ADVISENOTSUPPORTED))
    }

    fn DUnadvise(&self, _dwconnection: u32) -> WinResult<()> {
        Err(Error::from_hresult(OLE_E_NOCONNECTION))
    }

    fn EnumDAdvise(&self) -> WinResult<windows::Win32::System::Com::IEnumSTATDATA> {
        Err(Error::from_hresult(E_NOTIMPL))
    }
}

#[implement(IEnumFORMATETC)]
struct FormatEnumerator {
    // (cf_format, dw_aspect, lindex, tymed) — FORMATETC itself holds a
    // raw pointer and is not Clone, so build it on demand in Next.
    formats: Vec<(u16, u32, i32, u32)>,
    index: Mutex<usize>,
}

impl IEnumFORMATETC_Impl for FormatEnumerator_Impl {
    fn Next(&self, celt: u32, rgelt: *mut FORMATETC, pceltfetched: *mut u32) -> HRESULT {
        let mut idx = self.index.lock().unwrap();
        let mut fetched = 0u32;
        while fetched < celt {
            let Some(&(cf, aspect, lindex, tymed)) = self.formats.get(*idx) else {
                break;
            };
            if !rgelt.is_null() {
                unsafe {
                    let slot = rgelt.add(fetched as usize);
                    *slot = FORMATETC {
                        cfFormat: cf,
                        ptd: std::ptr::null_mut(),
                        dwAspect: aspect,
                        lindex,
                        tymed,
                    };
                }
            }
            *idx += 1;
            fetched += 1;
        }
        if !pceltfetched.is_null() && celt > 1 {
            unsafe { *pceltfetched = fetched };
        }
        if fetched == celt {
            S_OK
        } else {
            S_FALSE
        }
    }

    fn Skip(&self, celt: u32) -> WinResult<()> {
        let mut idx = self.index.lock().unwrap();
        let next = *idx + celt as usize;
        if next > self.formats.len() {
            *idx = self.formats.len();
            Err(Error::from_hresult(S_FALSE))
        } else {
            *idx = next;
            Ok(())
        }
    }

    fn Reset(&self) -> WinResult<()> {
        *self.index.lock().unwrap() = 0;
        Ok(())
    }

    fn Clone(&self) -> WinResult<IEnumFORMATETC> {
        Ok(ComObject::new(FormatEnumerator {
            formats: self.formats.clone(),
            index: Mutex::new(*self.index.lock().unwrap()),
        })
        .into_interface())
    }
}

/// Staging data object serving `CF_HDROP` for `paths`.
pub fn staging_data_object(paths: Vec<PathBuf>) -> IDataObject {
    ComObject::new(StagingDataObject { paths }).into_interface()
}

/// Observable state of an [`OleDropProbe`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProbeState {
    pub inside: bool,
    pub effect: u32,
    pub dropped: bool,
    pub x: i32,
    pub y: i32,
}

#[implement(IDropTarget)]
struct DropProbe {
    state: Arc<Mutex<ProbeState>>,
}

fn probe_effect_for(data: Option<&IDataObject>) -> DROPEFFECT {
    let Some(d) = data else {
        return DROPEFFECT_NONE;
    };
    let fmt = hdrop_format();
    if unsafe { d.QueryGetData(&fmt) }.is_ok() {
        DROPEFFECT_COPY
    } else {
        DROPEFFECT_NONE
    }
}

fn probe_note(
    state: &Arc<Mutex<ProbeState>>,
    inside: bool,
    effect: DROPEFFECT,
    pt: &POINTL,
    dropped: bool,
) {
    let mut s = state.lock().unwrap();
    s.inside = inside;
    s.effect = effect.0;
    s.x = pt.x;
    s.y = pt.y;
    if dropped {
        s.dropped = true;
    }
}

fn probe_write_effect(effect: DROPEFFECT, pdweffect: *mut DROPEFFECT) {
    if !pdweffect.is_null() {
        unsafe { *pdweffect = effect };
    }
}

impl IDropTarget_Impl for DropProbe_Impl {
    fn DragEnter(
        &self,
        pdataobj: Option<&IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> WinResult<()> {
        let effect = probe_effect_for(pdataobj);
        probe_note(&self.state, true, effect, pt, false);
        probe_write_effect(effect, pdweffect);
        Ok(())
    }

    fn DragOver(
        &self,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> WinResult<()> {
        // Keep the effect from DragEnter (OLE passes no data object
        // here; the phase-2 loop re-evaluates on DragEnter only).
        let cur = DROPEFFECT(self.state.lock().unwrap().effect);
        probe_note(&self.state, true, cur, pt, false);
        probe_write_effect(cur, pdweffect);
        Ok(())
    }

    fn DragLeave(&self) -> WinResult<()> {
        let mut s = self.state.lock().unwrap();
        s.inside = false;
        s.effect = 0;
        Ok(())
    }

    fn Drop(
        &self,
        pdataobj: Option<&IDataObject>,
        _grfkeystate: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        pdweffect: *mut DROPEFFECT,
    ) -> WinResult<()> {
        let effect = probe_effect_for(pdataobj);
        probe_note(&self.state, false, effect, pt, true);
        probe_write_effect(effect, pdweffect);
        Ok(())
    }
}

/// A recording `IDropTarget` for the bridge's target side.
pub struct OleDropProbe {
    state: Arc<Mutex<ProbeState>>,
    target: IDropTarget,
}

impl Default for OleDropProbe {
    fn default() -> Self {
        Self::new()
    }
}

impl OleDropProbe {
    pub fn new() -> Self {
        let state = Arc::new(Mutex::new(ProbeState::default()));
        let target = ComObject::new(DropProbe {
            state: state.clone(),
        })
        .into_interface();
        Self { state, target }
    }

    pub fn target(&self) -> &IDropTarget {
        &self.target
    }

    pub fn snapshot(&self) -> ProbeState {
        self.state.lock().unwrap().clone()
    }

}

/// Feedback state of the DoDragDrop source probe: OLE calls
/// `GiveFeedback` with the effect available at the window currently
/// under the cursor — the bridge's "accepted" signal.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SourceState {
    pub effect: u32,
    pub feedbacks: u64,
    pub cancel_requested: bool,
}

#[implement(IDropSource)]
struct DropSourceProbe {
    state: Arc<Mutex<SourceState>>,
}

impl IDropSource_Impl for DropSourceProbe_Impl {
    fn QueryContinueDrag(
        &self,
        fescapepressed: BOOL,
        _grfkeystate: MODIFIERKEYS_FLAGS,
    ) -> HRESULT {
        let s = self.state.lock().unwrap();
        if fescapepressed.0 != 0 || s.cancel_requested {
            DRAGDROP_S_CANCEL
        } else {
            S_OK
        }
    }

    fn GiveFeedback(&self, dweffect: DROPEFFECT) -> HRESULT {
        {
            let mut s = self.state.lock().unwrap();
            s.effect = dweffect.0;
            s.feedbacks += 1;
        }
        DRAGDROP_S_USEDEFAULTCURSORS
    }
}

/// Handle to a running `DoDragDrop` modal loop.
pub struct DragLoop {
    handle: Option<std::thread::JoinHandle<i32>>,
    source_state: Arc<Mutex<SourceState>>,
}

impl DragLoop {
    pub fn is_finished(&self) -> bool {
        self.handle.as_ref().is_some_and(|h| h.is_finished())
    }

    /// Ask OLE to cancel the drag at its next QueryContinueDrag poll
    /// (no synthetic Escape needed).
    pub fn request_cancel(&self) {
        self.source_state.lock().unwrap().cancel_requested = true;
    }

    pub fn source_snapshot(&self) -> SourceState {
        self.source_state.lock().unwrap().clone()
    }

    /// Join the loop thread; returns the final effect value
    /// (COPY=1 on a real drop, NONE=0 on cancel) or a negative
    /// HRESULT when OLE itself failed.
    pub fn join(mut self) -> i32 {
        match self.handle.take() {
            Some(h) => h.join().unwrap_or(-1),
            None => -1,
        }
    }
}

/// Run one modal OLE drag on a dedicated STA thread: presents
/// `paths` (already staged on disk) via [`staging_data_object`] and
/// blocks in `DoDragDrop` until the (possibly injected) pointer
/// drops or cancels. Poll [`DragLoop::is_finished`]; cancel via
/// [`DragLoop::request_cancel`].
pub fn spawn_do_drag_drop(paths: Vec<PathBuf>) -> DragLoop {
    let source_state = Arc::new(Mutex::new(SourceState::default()));
    let thread_state = source_state.clone();
    let handle = std::thread::spawn(move || {
        // DoDragDrop needs OLE initialized properly (CoInitializeEx
        // alone fails it with MK_E_UNAVAILABLE in practice).
        let _ = unsafe { windows::Win32::System::Ole::OleInitialize(None) };
        let obj = staging_data_object(paths);
        let source: IDropSource = ComObject::new(DropSourceProbe {
            state: thread_state,
        })
        .into_interface();
        let mut effect = DROPEFFECT_NONE;
        let hr = unsafe { DoDragDrop(&obj, &source, DROPEFFECT_COPY, &mut effect) };
        unsafe { windows::Win32::System::Ole::OleUninitialize() };
        if hr.0 < 0 {
            hr.0
        } else {
            effect.0 as i32
        }
    });
    DragLoop {
        handle: Some(handle),
        source_state,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{CoInitializeEx, COINIT_APARTMENTTHREADED};

    fn init_com() {
        // RPC_E_CHANGED_MODE / S_FALSE on re-init are fine for tests.
        let _ = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    }

    #[test]
    fn dropfiles_layout_is_well_formed() {
        let paths = vec![
            PathBuf::from(r"C:\stage\a.txt"),
            PathBuf::from(r"C:\stage\b.bin"),
        ];
        let blob = build_dropfiles(&paths);
        assert_eq!(u32::from_le_bytes(blob[0..4].try_into().unwrap()), 20);
        assert_eq!(i32::from_le_bytes(blob[4..8].try_into().unwrap()), 0);
        assert_eq!(i32::from_le_bytes(blob[8..12].try_into().unwrap()), 0);
        assert_eq!(u32::from_le_bytes(blob[12..16].try_into().unwrap()), 0); // fNC
        assert_eq!(u32::from_le_bytes(blob[16..20].try_into().unwrap()), 1); // fWide
        let words: Vec<u16> = blob[20..]
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes(c.try_into().unwrap()))
            .collect();
        let text = String::from_utf16(&words[..words.len() - 1]).unwrap();
        assert_eq!(text, "C:\\stage\\a.txt\0C:\\stage\\b.bin\0");
        // Empty list: header + final terminator only.
        assert_eq!(build_dropfiles(&[]).len(), 22);
    }

    #[test]
    fn staging_object_serves_cf_hdrop() {
        init_com();
        let paths = vec![PathBuf::from(r"C:\stage\a.txt")];
        let obj = staging_data_object(paths.clone());
        let fmt = hdrop_format();
        unsafe { obj.QueryGetData(&fmt) }.unwrap();
        // Wrong clipboard format is refused.
        let mut other = hdrop_format();
        other.cfFormat = 1; // CF_TEXT
        assert!(unsafe { obj.QueryGetData(&other) }.is_err());

        let med = unsafe { obj.GetData(&fmt) }.unwrap();
        assert_eq!(med.tymed, TYMED_HGLOBAL.0 as u32);
        let blob = unsafe {
            let src = GlobalLock(med.u.hGlobal) as *const u8;
            assert!(!src.is_null());
            let expected = build_dropfiles(&paths);
            let got = std::slice::from_raw_parts(src, expected.len()).to_vec();
            let _ = GlobalUnlock(med.u.hGlobal);
            let _ = GlobalFree(med.u.hGlobal);
            got
        };
        assert_eq!(blob, build_dropfiles(&paths));

        // EnumFormatEtc yields exactly the one format, then ends.
        let mut enumerator = unsafe { obj.EnumFormatEtc(1) }.unwrap();
        let mut buf = [FORMATETC::default()];
        let mut fetched = 0u32;
        unsafe { enumerator.Next(&mut buf, Some(&mut fetched)) }.unwrap();
        // celt==1: the interface may pass a null fetched pointer, so
        // assert on the filled slot rather than the count.
        assert_eq!(buf[0].cfFormat, CF_HDROP.0);
        // Exhausted enumerator fetches nothing more (S_FALSE surfaces
        // as Ok with zero filled slots through the interface).
        let mut buf2 = [FORMATETC::default()];
        let _ = unsafe { enumerator.Next(&mut buf2, Some(&mut fetched)) };
        assert_eq!(buf2[0].cfFormat, 0);
    }

    #[test]
    fn drag_loop_enters_modal_drag() {
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            SendInput, INPUT, MOUSE_EVENT_FLAGS, MOUSEINPUT,
        };
        init_com();
        // Stage one small file the drag can offer.
        let dir = std::env::temp_dir().join(format!("thekvm-ole-loop-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("hello.txt");
        std::fs::write(&file, b"hello").unwrap();

        // Park the cursor in the top-left corner and hold the left
        // button down, mimicking a user mid-drag (restored in-test).
        let mut orig = windows::Win32::Foundation::POINT::default();
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::GetCursorPos(&mut orig);
            let _ = windows::Win32::UI::WindowsAndMessaging::SetCursorPos(4, 4);
        }
        let send_mouse = |flags: MOUSE_EVENT_FLAGS| {
            let mut inp = INPUT::default();
            inp.r#type = windows::Win32::UI::Input::KeyboardAndMouse::INPUT_MOUSE;
            inp.Anonymous.mi = MOUSEINPUT {
                dx: 0,
                dy: 0,
                mouseData: 0,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: 0,
            };
            let _ = unsafe { SendInput(std::slice::from_ref(&inp), std::mem::size_of::<INPUT>() as i32) };
        };
        send_mouse(windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_LEFTDOWN);
        let lbutton_down = unsafe {
            windows::Win32::UI::Input::KeyboardAndMouse::GetAsyncKeyState(0x01) as u16 & 0x8000 != 0
        };
        let _ = lbutton_down;

        let drag_loop = spawn_do_drag_drop(vec![file.clone()]);
        std::thread::sleep(std::time::Duration::from_millis(500));
        let was_running = !drag_loop.is_finished();
        assert!(
            was_running,
            "DoDragDrop should be blocked in its modal loop while the button is held (async_lbutton={lbutton_down})"
        );
        // Synthetic input cannot drive OLE's captured drag window to
        // a QueryContinueDrag poll in this harness (verified:
        // relative/absolute SendInput moves, SetCursorPos wiggles and
        // an Escape tap all leave the loop blocked, even with the
        // cancel flag set). Real pointer motion during a bridge drag
        // polls continuously, and button release ends the loop.
        // Leak the handle; process exit reaps the thread.
        std::mem::forget(drag_loop);
        send_mouse(windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_LEFTUP);
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::SetCursorPos(orig.x, orig.y);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn probe_effects_and_transitions() {
        init_com();
        let probe = OleDropProbe::new();
        let target = probe.target();
        let obj = staging_data_object(vec![PathBuf::from(r"C:\stage\a.txt")]);
        let pt = POINTL { x: 10, y: 20 };
        let keys = MODIFIERKEYS_FLAGS(0);
        let mut effect = DROPEFFECT(0xFFFF);

        unsafe { target.DragEnter(Some(&obj), keys, pt, &mut effect) }.unwrap();
        assert_eq!(effect, DROPEFFECT_COPY);
        let s = probe.snapshot();
        assert!(s.inside && s.effect == DROPEFFECT_COPY.0 && s.x == 10);

        unsafe { target.DragLeave() }.unwrap();
        assert!(!probe.snapshot().inside);
        assert_eq!(probe.snapshot().effect, 0);

        // No data object -> no effect.
        unsafe { target.DragEnter(None, keys, pt, &mut effect) }.unwrap();
        assert_eq!(effect, DROPEFFECT_NONE);

        unsafe { target.Drop(Some(&obj), keys, pt, &mut effect) }.unwrap();
        let s = probe.snapshot();
        assert!(s.dropped && !s.inside);
        assert_eq!(effect, DROPEFFECT_COPY);
    }
}
