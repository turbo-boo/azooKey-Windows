use std::collections::HashMap;

use crate::{engine::state::IMEState, globals::GUID_DISPLAY_ATTRIBUTE};

use super::{factory::TextServiceFactory_Impl, message_window::MessageWindow};
use windows::{
    core::{s, w, Interface as _, HRESULT},
    Win32::{
        Foundation::BOOL,
        System::LibraryLoader::{GetModuleHandleW, GetProcAddress},
        UI::TextServices::{
            ITfCategoryMgr, ITfKeyEventSink, ITfKeystrokeMgr, ITfLangBarItemButton,
            ITfLangBarItemMgr, ITfSource, ITfTextInputProcessorEx_Impl, ITfTextInputProcessor_Impl,
            ITfThreadFocusSink, ITfThreadMgr, ITfThreadMgrEventSink,
        },
    },
};

use anyhow::{Context, Result};

/// The category manager, obtained without COM. The text service registers
/// GUID_TFCAT_TIPCAP_COMLESS, so TSF may activate it in a thread that never
/// initialized COM, where CoCreateInstance fails. msctf.dll, which is
/// calling Activate, exports TF_CreateCategoryMgr for this case; the import
/// libraries do not, so it is looked up at run time.
fn category_mgr() -> Result<ITfCategoryMgr> {
    type CreateCategoryMgr = unsafe extern "system" fn(*mut *mut std::ffi::c_void) -> HRESULT;
    unsafe {
        let msctf = GetModuleHandleW(w!("msctf.dll"))?;
        let create = GetProcAddress(msctf, s!("TF_CreateCategoryMgr"))
            .context("msctf.dll does not export TF_CreateCategoryMgr")?;
        let create: CreateCategoryMgr = std::mem::transmute(create);
        let mut category_mgr = std::ptr::null_mut();
        create(&mut category_mgr).ok()?;
        // the out pointer carries a reference, which from_raw takes over
        Ok(ITfCategoryMgr::from_raw(category_mgr))
    }
}

impl ITfTextInputProcessor_Impl for TextServiceFactory_Impl {
    #[macros::anyhow]
    #[tracing::instrument(skip(self))]
    fn Activate(&self, ptim: Option<&ITfThreadMgr>, tid: u32) -> Result<()> {
        tracing::debug!("Activated with tid: {tid}");

        let result = self.activate(ptim, tid);
        if let Err(error) = &result {
            // TSF does not call Deactivate after a failed Activate, so undo
            // what was registered; otherwise the sinks stay advised and the
            // self-reference keeps this object alive.
            tracing::error!("Activate failed, undoing it: {error:?}");
            if let Err(error) = self.release_registrations() {
                tracing::error!("Undoing the failed activation: {error:?}");
            }
        } else {
            tracing::debug!("Activate success");
        }
        result
    }

    #[macros::anyhow]
    #[tracing::instrument(skip(self))]
    fn Deactivate(&self) -> Result<()> {
        tracing::debug!("Deactivated");
        let _own = self.own_activity();

        // Every registration must be removed even if an earlier step fails,
        // e.g. when the server has already exited.
        let mut failed = false;
        let mut check = |step: &str, result: Result<()>| {
            if let Err(error) = result {
                tracing::error!("Deactivate: {step} failed: {error:?}");
                failed = true;
            }
        };

        check("end composition", self.end_composition_on_deactivate());

        // persist learning memory when the text service is deactivated
        check(
            "flush learning",
            (|| {
                let ipc_service = IMEState::get()?.ipc_service.clone();
                if let Some(mut ipc_service) = ipc_service {
                    ipc_service.flush_learning()?;
                }
                Ok(())
            })(),
        );

        check("remove registrations", self.release_registrations());

        if failed {
            anyhow::bail!("Deactivate completed with errors");
        }
        tracing::debug!("Deactivate success");

        Ok(())
    }
}

impl TextServiceFactory_Impl {
    fn activate(&self, ptim: Option<&ITfThreadMgr>, tid: u32) -> Result<()> {
        // The server is connected to on the first key (IMEState::ipc_service):
        // every application that loads the text service activates it, most
        // without ever typing, and none should wait for the server here.
        let mut text_service = self.borrow_mut()?;

        text_service.tid = tid;
        text_service.activation += 1;
        // Sinks registered below need this object's interfaces. TSF holds a
        // reference from Activate to Deactivate, so the self-reference kept
        // until Deactivate does not outlive it.
        text_service.this = Some(self.interface()?);
        // without it only F5 (AI conversion) fails; typing is unaffected
        text_service.message_window = MessageWindow::create(self)
            .inspect_err(|error| tracing::warn!("Cannot create the message window: {error:?}"))
            .ok();
        let thread_mgr = ptim.context("Thread manager is null")?;
        text_service.thread_mgr = Some(thread_mgr.clone());

        // initialize key event sink
        tracing::debug!("AdviseKeyEventSink");

        unsafe {
            thread_mgr.cast::<ITfKeystrokeMgr>()?.AdviseKeyEventSink(
                tid,
                &text_service.this::<ITfKeyEventSink>()?,
                BOOL::from(true),
            )?;
        };
        text_service.key_event_sink_advised = true;

        // initialize thread manager event sink
        tracing::debug!("AdviseThreadMgrEventSink");
        unsafe {
            let cookie = thread_mgr.cast::<ITfSource>()?.AdviseSink(
                &ITfThreadMgrEventSink::IID,
                &text_service.this::<ITfThreadMgrEventSink>()?,
            )?;
            text_service.thread_mgr_sink_cookie = Some(cookie);
        };

        // republishes the input mode when the UI thread gets the focus back
        tracing::debug!("AdviseThreadFocusSink");
        unsafe {
            let cookie = thread_mgr.cast::<ITfSource>()?.AdviseSink(
                &ITfThreadFocusSink::IID,
                &text_service.this::<ITfThreadFocusSink>()?,
            )?;
            text_service.thread_focus_sink_cookie = Some(cookie);
        };

        // initialize text layout sink
        tracing::debug!("AdviseTextLayoutSink");
        let doc_mgr = unsafe { thread_mgr.GetFocus() };
        if let Ok(doc_mgr) = doc_mgr {
            // without it the candidate window only follows key strokes
            if let Err(error) = text_service.advise_text_layout_sink(doc_mgr) {
                tracing::warn!("Cannot follow the document's layout: {error:?}");
            }
        }

        // initialize display attribute
        tracing::debug!("Initialize display attribute");
        let atom_map = unsafe {
            let mut map = HashMap::new();
            let atom = category_mgr()?.RegisterGUID(&GUID_DISPLAY_ATTRIBUTE)?;
            map.insert(GUID_DISPLAY_ATTRIBUTE, atom);
            map
        };

        text_service.display_attribute_atom = atom_map;

        let button = text_service.this::<ITfLangBarItemButton>()?;
        // AddItem calls back into the item (GetInfo, AdviseSink, GetIcon)
        drop(text_service);

        // initialize langbar; without it only the mode icon is missing
        tracing::debug!("Initialize langbar");
        match unsafe { thread_mgr.cast::<ITfLangBarItemMgr>()?.AddItem(&button) } {
            Ok(()) => self.borrow_mut()?.lang_bar_item_added = true,
            Err(error) => tracing::warn!("Cannot add the language bar item: {error:?}"),
        }
        if let Ok(mode) = IMEState::get().map(|state| state.input_mode.clone()) {
            self.update_open_close(&mode);
        }
        // without it the application cannot switch the mode
        if let Err(error) = self.advise_compartment_sinks() {
            tracing::warn!("Cannot follow the open/close state: {error:?}");
        }

        Ok(())
    }

    /// Removes what Activate registered, as far as it got, and drops the
    /// self-reference. Every step runs even if an earlier one fails, e.g.
    /// when the server has already exited.
    fn release_registrations(&self) -> Result<()> {
        let mut failed = false;
        let mut check = |step: &str, result: Result<()>| {
            if let Err(error) = result {
                tracing::error!("{step} failed: {error:?}");
                failed = true;
            }
        };

        let mut text_service = self.borrow_mut()?;
        if let Some(thread_mgr) = text_service.thread_mgr.clone() {
            if std::mem::take(&mut text_service.key_event_sink_advised) {
                tracing::debug!("UnadviseKeyEventSink");
                check(
                    "unadvise key event sink",
                    (|| unsafe {
                        thread_mgr
                            .cast::<ITfKeystrokeMgr>()?
                            .UnadviseKeyEventSink(text_service.tid)?;
                        Ok(())
                    })(),
                );
            }

            if std::mem::take(&mut text_service.lang_bar_item_added) {
                tracing::debug!("Remove langbar");
                check(
                    "remove langbar item",
                    (|| unsafe {
                        thread_mgr
                            .cast::<ITfLangBarItemMgr>()?
                            .RemoveItem(&text_service.this::<ITfLangBarItemButton>()?)?;
                        Ok(())
                    })(),
                );
            }

            if let Some(cookie) = text_service.thread_focus_sink_cookie.take() {
                tracing::debug!("UnadviseThreadFocusSink");
                check(
                    "unadvise thread focus sink",
                    (|| unsafe {
                        thread_mgr.cast::<ITfSource>()?.UnadviseSink(cookie)?;
                        Ok(())
                    })(),
                );
            }

            if let Some(cookie) = text_service.thread_mgr_sink_cookie.take() {
                tracing::debug!("UnadviseThreadMgrEventSink");
                check(
                    "unadvise thread manager event sink",
                    (|| unsafe {
                        thread_mgr.cast::<ITfSource>()?.UnadviseSink(cookie)?;
                        Ok(())
                    })(),
                );
            }
        }

        for (compartment, cookie) in std::mem::take(&mut text_service.compartment_sinks) {
            tracing::debug!("Unadvise compartment event sink");
            check(
                "unadvise compartment event sink",
                (|| unsafe {
                    compartment.cast::<ITfSource>()?.UnadviseSink(cookie)?;
                    Ok(())
                })(),
            );
        }

        tracing::debug!("UnadviseTextLayoutSink");
        check(
            "unadvise text layout sink",
            text_service.unadvise_text_layout_sink(),
        );

        text_service.display_attribute_atom.clear();
        text_service.tid = 0;
        text_service.activation += 1;
        text_service.thread_mgr = None;
        // break the self-reference so TSF's release can free this instance
        text_service.this = None;
        // destroys the window; results still in flight are dropped
        text_service.message_window = None;
        drop(text_service);
        // RemoveItem unadvises it; do not keep the language bar alive if not
        check(
            "drop language bar sink",
            self.lang_bar_sink().map(|mut sink| *sink = None),
        );

        if failed {
            anyhow::bail!("some registrations could not be removed");
        }
        Ok(())
    }
}

impl ITfTextInputProcessorEx_Impl for TextServiceFactory_Impl {
    #[macros::anyhow]
    fn ActivateEx(&self, ptim: Option<&ITfThreadMgr>, tid: u32, _dwflags: u32) -> Result<()> {
        // called when the text service is activated
        // if this function is implemented, the Activate() function won't be called
        // so we need to call the Activate function manually
        tracing::debug!("Activated(Ex) with tid: {tid}");
        self.Activate(ptim, tid)?;
        Ok(())
    }
}
#[cfg(test)]
mod tests {
    use std::{
        sync::{mpsc, Mutex},
        time::Duration,
    };

    use windows::Win32::{
        System::LibraryLoader::GetModuleHandleW, UI::TextServices::ITfTextInputProcessor,
    };

    use crate::{
        globals::{DllModule, DLL_INSTANCE},
        tsf::factory::TextServiceFactory,
    };

    #[test]
    fn activate_returns_instead_of_waiting_on_its_own_lock() {
        let (done, finished) = mpsc::channel();
        // COM objects stay on the thread that created them
        std::thread::spawn(move || {
            let mut dll = DllModule::new();
            dll.hinst = Some(unsafe { GetModuleHandleW(None) }.unwrap());
            let _ = DLL_INSTANCE.set(Mutex::new(dll));

            let tip: ITfTextInputProcessor = TextServiceFactory::create().unwrap();
            // Without a thread manager Activate fails, but only after it has
            // taken every lock it uses (DLL module, message window).
            let result = unsafe { tip.Activate(None, 1) };
            done.send(result.is_err()).unwrap();
        });

        let returned = finished.recv_timeout(Duration::from_secs(30));
        assert_eq!(returned, Ok(true), "Activate did not return");
    }
}
