//! Parameter writes that never make the window wait: the window shows the value at once, sends
//! it through [`Backend::set_param`], and settles when the answer comes ([`Incoming::SetDone`]).
//! The service gathers writes to a real device (200 ms, at most 5 a second), so a slider
//! dragged on a real microphone would otherwise freeze the window at every send.

use super::{NorseVoiceApp, problem_for};
use crate::backend::{BackendError, SetAsk};
use nv_core::Value;
use nv_ipc::Response;
use std::collections::HashMap;

/// The writes the window has sent and not had the newest answer to.
#[derive(Default)]
pub(super) struct PendingSets {
    /// The last number handed out.
    last: u64,
    /// The newest write sent per (device, parameter).
    newest: HashMap<(String, String), u64>,
}

impl PendingSets {
    /// Numbers a write and marks it as the newest for its parameter.
    fn ask(&mut self, device: &str, param: &str, value: Value) -> SetAsk {
        self.last += 1;
        self.newest
            .insert((device.to_owned(), param.to_owned()), self.last);
        SetAsk {
            seq: self.last,
            device: device.to_owned(),
            param: param.to_owned(),
            value,
        }
    }

    /// Whether `ask` was the newest write for its parameter; then nothing is pending for it
    /// any more.
    fn settle(&mut self, ask: &SetAsk) -> bool {
        let key = (ask.device.clone(), ask.param.clone());
        match self.newest.get(&key) {
            Some(&n) if n > ask.seq => false,
            _ => {
                self.newest.remove(&key);
                true
            }
        }
    }

    /// Whether a newer write than the last answer is on its way for this parameter.
    #[cfg(test)]
    pub(super) fn waiting(&self, device: &str, param: &str) -> bool {
        self.newest
            .contains_key(&(device.to_owned(), param.to_owned()))
    }
}

impl NorseVoiceApp {
    /// Writes a parameter of the selected device: shown now, sent without waiting.
    pub(super) fn set_param_async(&mut self, id: &str, value: Value) {
        let Some(dev) = self.selected.clone() else {
            return;
        };
        let ask = self.sets.ask(&dev, id, value);
        // The value shown is the one asked for; the answer (or a read-back) corrects it.
        self.set_local(id, value);
        if let Some(crate::backend::Incoming::SetDone { ask, answer }) = self.backend.set_param(ask)
        {
            self.on_set_done(ask, *answer);
        }
    }

    /// The answer to a write. One to an older value than the newest sent leaves the screen alone.
    pub(super) fn on_set_done(&mut self, ask: SetAsk, answer: Result<Response, BackendError>) {
        let newest = self.sets.settle(&ask);
        match answer {
            Ok(Response::Set { value }) => {
                self.studio
                    .on_device_param_changed(&ask.device, &ask.param, value);
                if newest
                    && self.selected.as_deref() == Some(ask.device.as_str())
                    && self.dragging.as_deref() != Some(ask.param.as_str())
                {
                    self.set_local(&ask.param, value);
                }
                self.edited.insert(ask.device);
            }
            Ok(_) => {}
            // A newer write is on its way and will settle what is shown.
            Err(_) if !newest => {}
            Err(e) => {
                if matches!(
                    e,
                    BackendError::NotRunning(_) | BackendError::Lost(_) | BackendError::Timeout
                ) {
                    self.lost(&e);
                } else {
                    let label = self
                        .params
                        .iter()
                        .find(|p| p.id == ask.param)
                        .map_or(ask.param.clone(), |p| p.label.clone());
                    self.problem =
                        Some(problem_for(&format!("change {}", label.to_lowercase()), &e));
                }
                // Show what the device really has, not what we hoped for.
                if self.service_down.is_none() {
                    self.load_state();
                }
            }
        }
    }
}
