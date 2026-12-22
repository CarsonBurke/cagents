//! Answering the prompts waiting on linked devices with the automations here;
//! see [`crate::automations::prompts::remote`] and, for the device's side,
//! [`super::remote`].
//!
//! While an automation here answers prompts in every project, this daemon
//! keeps a connection open to each device a person allows it to answer
//! prompts on. Over it the device gives the prompts waiting there, which are
//! decided beside this computer's own, and takes each decision. Only the
//! device knows whether a prompt still waits, so it applies a decision or
//! refuses it, and this computer records what came of it.
//!
//! What a device was not told yet is kept here until its connection is made
//! again. Nothing of it needs to outlive the daemon: a device offers a prompt
//! it heard nothing about again.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::{Mutex, MutexGuard},
    time::Instant,
};

use uuid::Uuid;

use super::{By, Handle, Key, PendingAnswer, agent_execution, chat, failed, record, stands};
use crate::{
    automations::prompts::{
        Decision, Outcome, PromptContext,
        remote::{Answer, Answered, Decider, Offer, Reply, Request, Waiting},
    },
    control::{ControlClient, ControlError},
    device_trust::{DeviceRelayStatus, RELAY_WATCH, RelayState},
    host::{
        agent_execution::mailbox::devices::{Control, Failure, REQUEST, Relays, answered, keep},
        device_trust::{self as trust, Purpose},
    },
    terminal_ipc::ProtocolErrorCode,
};

#[derive(Default)]
pub(super) struct Devices {
    relays: Relays,
    state: Mutex<State>,
}

#[derive(Default)]
struct State {
    /// Whether the links were read since they last changed.
    links_read: bool,
    /// The automation deciding the devices' prompts.
    by: Option<Decider>,
    devices: BTreeMap<String, Device>,
}

#[derive(Default)]
struct Device {
    /// The prompts that waited there when it last said.
    offers: BTreeMap<Key, PromptContext>,
    /// What it is still to be told: the decisions, and the prompts no
    /// automation will decide.
    answers: Vec<PendingAnswer>,
    left: BTreeSet<Key>,
}

impl Devices {
    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Stops answering the prompts of any device a person no longer allows,
    /// so nothing more reaches it once this returns, and has the links read
    /// again at the next look. Returns the decisions it will never be told.
    pub(super) fn links_changed(&self) -> Vec<PendingAnswer> {
        let allowed = trust::allowed_devices(Purpose::Prompts).unwrap_or_else(|error| {
            // One of them may just have been stopped.
            tracing::warn!(%error, "cannot read this computer's device links; prompts on devices wait until it can");
            Vec::new()
        });
        self.relays.stop_but(&allowed);
        let untold = self.forget_but(&allowed);
        // Last, so a look under way, whose device this may just have stopped,
        // is followed by one that reads the links afresh.
        self.state().links_read = false;
        untold
    }

    /// How the connection to each device stands.
    pub(super) fn statuses(&self) -> Vec<DeviceRelayStatus> {
        self.relays.statuses()
    }

    /// Watches the devices a person allows for prompts `by` decides, and no
    /// others. Returns the decisions the ones it stopped watching will never
    /// be told.
    pub(super) fn follow(&self, owner: &Handle, by: Option<Decider>) -> Vec<PendingAnswer> {
        let (reads, renamed) = {
            let mut state = self.state();
            let renamed = state.by != by;
            state.by.clone_from(&by);
            (
                !std::mem::replace(&mut state.links_read, true) || renamed,
                renamed,
            )
        };
        if !reads {
            return Vec::new();
        }
        // A unit test's daemon reaches none of the devices of whoever runs it.
        let allowed = if by.is_none() || cfg!(test) {
            Ok(Vec::new())
        } else {
            trust::allowed_devices(Purpose::Prompts)
        };
        let untold = match allowed {
            Ok(allowed) => {
                let untold = self.only(&allowed);
                let owner = owner.clone();
                self.relays
                    .follow(&allowed, "device-prompts", move |device, control| {
                        watch(&owner, device, control);
                    });
                untold
            }
            // Those watched already stay so: each was allowed when the links
            // last changed.
            Err(error) => {
                tracing::warn!(%error, "cannot read this computer's device links; trying again at the next look");
                self.state().links_read = false;
                Vec::new()
            }
        };
        if renamed {
            // The next watch says who decides now.
            let watched: Vec<String> = self.state().devices.keys().cloned().collect();
            for device in &watched {
                self.relays.renew(device);
            }
        }
        untold
    }

    /// Keeps what waits on each device in `allowed`, and no other. Returns
    /// what those were still to be told.
    fn only(&self, allowed: &[String]) -> Vec<PendingAnswer> {
        let untold = self.forget_but(allowed);
        let mut state = self.state();
        for device in allowed {
            state.devices.entry(device.clone()).or_default();
        }
        untold
    }

    /// Forgets every device not in `allowed`, returning what each was still
    /// to be told.
    fn forget_but(&self, allowed: &[String]) -> Vec<PendingAnswer> {
        let mut state = self.state();
        let mut untold = Vec::new();
        state.devices.retain(|device, kept| {
            let keeps = allowed.contains(device);
            if !keeps {
                untold.append(&mut kept.answers);
            }
            keeps
        });
        untold
    }

    /// The prompts waiting on devices. Of a device out of reach, only those a
    /// run is `deciding` already: a new run could tell it nothing.
    pub(super) fn waiting(
        &self,
        deciding: impl Fn(&Key, &chat::Request) -> bool,
    ) -> Vec<(Key, chat::Request)> {
        let reached: BTreeSet<String> = self
            .statuses()
            .into_iter()
            .filter(|status| matches!(status.state, RelayState::Connected | RelayState::Connecting))
            .map(|status| status.device)
            .collect();
        self.state()
            .devices
            .iter()
            .flat_map(|(device, kept)| {
                let reached = reached.contains(device);
                kept.offers.iter().map(move |offer| (reached, offer))
            })
            .filter(|(reached, (key, prompt))| *reached || deciding(key, &prompt.request))
            .map(|(_, (key, prompt))| (key.clone(), prompt.request.clone()))
            .collect()
    }

    /// What a run is told about the prompt `key` names on a device.
    pub(super) fn context(&self, key: &Key, reference: String) -> Result<PromptContext, String> {
        self.state()
            .devices
            .get(key.device.as_deref().unwrap_or_default())
            .and_then(|kept| kept.offers.get(key))
            .map(|prompt| PromptContext {
                reference,
                device: key.device.clone(),
                ..prompt.clone()
            })
            .ok_or_else(|| "The device no longer waits on it".into())
    }

    /// Tells the device `answer` is for, now or once it is in reach. Returns
    /// it when the device is no longer watched.
    pub(super) fn answer(&self, answer: PendingAnswer) -> Option<PendingAnswer> {
        let device = answer.key.device.clone().unwrap_or_default();
        match self.state().devices.get_mut(&device) {
            Some(kept) => kept.answers.push(answer),
            None => return Some(answer),
        }
        self.relays.renew(&device);
        None
    }

    /// Tells the devices which of the prompts they offer stay the person's:
    /// those `settled` here with no decision on its way.
    pub(super) fn leave(&self, settled: impl Fn(&Key, &chat::Request) -> bool) {
        let mut told = Vec::new();
        for (device, kept) in &mut self.state().devices {
            let before = kept.left.len();
            for (key, prompt) in &kept.offers {
                if settled(key, &prompt.request)
                    && !kept.answers.iter().any(|answer| answer.key == *key)
                {
                    kept.left.insert(key.clone());
                }
            }
            if kept.left.len() > before {
                told.push(device.clone());
            }
        }
        for device in told {
            self.relays.renew(&device);
        }
    }

    pub(super) fn stop(&self) {
        self.relays.stop();
        self.only(&[]);
    }

    /// Takes in every prompt that waits on `device` now.
    fn offered(&self, device: &str, prompts: Vec<Offer>) {
        let mut state = self.state();
        let Some(kept) = state.devices.get_mut(device) else {
            return;
        };
        kept.offers = prompts
            .into_iter()
            .map(|offer| (Key::on(device, &offer), offer.prompt))
            .collect();
        let offers = &kept.offers;
        kept.left.retain(|key| offers.contains_key(key));
    }

    /// Forgets `key`, which its device was told about and offers no longer.
    fn told(&self, device: &str, key: &Key) {
        if let Some(kept) = self.state().devices.get_mut(device) {
            kept.offers.remove(key);
            kept.left.remove(key);
        }
    }

    /// Takes the decision `id` off those `device` is to be told. False when
    /// the device stopped being watched, and it was recorded, meanwhile.
    fn take(&self, device: &str, id: Uuid) -> bool {
        self.state().devices.get_mut(device).is_some_and(|kept| {
            let before = kept.answers.len();
            kept.answers.retain(|answer| answer.decision.id != id);
            kept.answers.len() < before
        })
    }

    fn next_answer(&self, device: &str) -> Option<PendingAnswer> {
        self.state().devices.get(device)?.answers.first().cloned()
    }

    /// Notes whether `device` may have applied the decision `id` without
    /// saying so. False when it is no longer to be told it.
    fn note_sent(&self, device: &str, id: Uuid, sent: bool) -> bool {
        let mut state = self.state();
        let answer = state.devices.get_mut(device).and_then(|kept| {
            kept.answers
                .iter_mut()
                .find(|answer| answer.decision.id == id)
        });
        let Some(answer) = answer else {
            return false;
        };
        answer.sent = sent;
        true
    }

    fn next_left(&self, device: &str) -> Option<Key> {
        self.state().devices.get(device)?.left.first().cloned()
    }

    /// Tells `device`, over `client`, everything it is still to be told, and
    /// records what it did with each decision.
    fn tell(
        &self,
        registry: &agent_execution::SharedRegistry,
        device: &str,
        client: &mut ControlClient,
    ) -> Result<(), Failure> {
        while let Some(pending) = self.next_answer(device) {
            let PendingAnswer {
                key,
                expected,
                decision,
                ..
            } = &pending;
            let by = By::decided(decision);
            let told = if !stands(registry, &pending) {
                None
            } else {
                if !self.note_sent(device, decision.id, true) {
                    continue;
                }
                match ask(client, Request::Answer(wire(&pending)), REQUEST) {
                    Ok(Reply::Answered(became)) => Some(Ok(became)),
                    Ok(_) => return Err(out_of_turn()),
                    // One that can't be answered must not hold up the rest. Any
                    // other refusal, as by a stopping daemon, is of the
                    // connection, and says nothing about the prompt.
                    Err(Failure::Refused(ControlError::Remote {
                        code: ProtocolErrorCode::InvalidRequest | ProtocolErrorCode::Internal,
                        message,
                        retryable: false,
                    })) => Some(Err(message)),
                    Err(failure) => {
                        // Only a reply that never came leaves it in doubt.
                        if !matches!(failure, Failure::Failed(_)) {
                            self.note_sent(device, decision.id, pending.sent);
                        }
                        return Err(failure);
                    }
                }
            };
            let became = match told {
                None => pending.withdrawn(),
                Some(Err(error)) => failed(key, expected, &error, by, decision.at_ms),
                Some(Ok(Answered {
                    outcome,
                    action,
                    reason,
                })) => {
                    self.told(device, key);
                    // A device that restarted since forgot what it applied, and
                    // finds only that the prompt is gone.
                    let (outcome, reason) = match pending.unheard() {
                        Some(unheard) if outcome == Outcome::Superseded => {
                            (Outcome::Failed, unheard)
                        }
                        _ => (outcome, reason),
                    };
                    Decision {
                        outcome,
                        action,
                        reason,
                        ..decision.clone()
                    }
                }
            };
            if self.take(device, decision.id) {
                record(registry, &became);
            }
        }
        while let Some(key) = self.next_left(device) {
            let leave = Request::Leave {
                session: key.session,
                digest: key.prompt.clone(),
            };
            match ask(client, leave, REQUEST)? {
                Reply::Left => self.told(device, &key),
                _ => return Err(out_of_turn()),
            }
        }
        Ok(())
    }

    /// Waits until the prompts on `device` are no longer those it gave as
    /// `seen`, and takes them in. False when it waited in vain.
    fn look(
        &self,
        device: &str,
        client: &mut ControlClient,
        seen: &mut Option<String>,
        by: Decider,
    ) -> Result<bool, Failure> {
        let watch = Request::Watch {
            seen: seen.clone(),
            by,
        };
        // Longer than the device holds a watch, so only a lost connection
        // runs out of time.
        match ask(client, watch, RELAY_WATCH + REQUEST)? {
            Reply::Waiting(Waiting { seen: now, prompts }) => {
                *seen = Some(now);
                self.offered(device, prompts);
                Ok(true)
            }
            Reply::Unchanged => Ok(false),
            _ => Err(out_of_turn()),
        }
    }
}

/// Answers `device`'s prompts until stopped.
fn watch(owner: &Handle, device: &str, control: &Control) {
    let devices = &owner.0.devices;
    keep(device, Purpose::Prompts, control, |client, _, answered| {
        // Asked afresh over each connection, as what it offers may have
        // changed while it was out of reach.
        let mut seen = None;
        while !control.stopped() {
            let registry = {
                let Some(host) = owner.0.host.upgrade() else {
                    return Ok(());
                };
                agent_execution::registry(&host).map_err(Failure::Failed)?
            };
            devices.tell(&registry, device, client)?;
            let Some(by) = devices.state().by.clone() else {
                return Ok(());
            };
            if devices.look(device, client, &mut seen, by)? {
                owner.wake();
            }
            answered();
        }
        Ok(())
    });
}

fn wire(pending: &PendingAnswer) -> Answer {
    Answer {
        id: pending.decision.id,
        session: pending.key.session,
        digest: pending.key.prompt.clone(),
        by: Decider {
            automation: pending.decision.automation.unwrap_or_default(),
            name: pending.name.clone(),
        },
        verdict: pending.verdict.clone(),
    }
}

fn ask(
    client: &mut ControlClient,
    request: Request,
    within: std::time::Duration,
) -> Result<Reply, Failure> {
    client
        .device_prompts(request, Instant::now() + within)
        .map_err(answered)?
        .ok_or(Failure::Unsupported)
}

fn out_of_turn() -> Failure {
    Failure::Failed("the device answered out of turn".into())
}

#[cfg(test)]
#[path = "devices_tests.rs"]
mod tests;
