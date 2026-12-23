//! Requests sent in pieces: a follow-up that comes before anything came of the previous request takes it over,
//! so the bot answers both once instead of guessing at half a sentence.
use crate::{
    bounded::Bounded,
    inbound::{Event, Inbound},
    limits::Limits,
};
use bot_core::{
    id::{PrincipalId, ProfileId, RequestId, RunId},
    media::MAX_IMAGES_PER_TURN,
    port::{RunAdmin, RunStore},
    state::{Conversation, ConversationKind, RunState},
};
use serde_json::{Value, json};
use std::{
    sync::{Arc, Mutex, MutexGuard},
    time::{Duration, Instant},
};

/// People go on typing for a few seconds; later messages are requests of their own.
const WITHIN: Duration = Duration::from_secs(8);
/// How long a request already taken over waits for its follow-up to be accepted, which may need a redelivery.
const KEEP_TAKEN: Duration = Duration::from_secs(120);
const REMEMBERED: usize = 1_024;
const LABEL: &str = "shown as image ";

/// What a request said to the model.
#[derive(Clone)]
struct Said {
    text: String,
    images: Vec<Value>,
    attachments: Vec<String>,
    /// Somebody called the bot, so silence is no answer.
    called: bool,
}

/// One person in one chat conversation.
#[derive(Clone, Eq, PartialEq)]
struct Speaker {
    profile: ProfileId,
    chat: String,
    thread: Option<String>,
    principal: PrincipalId,
}

/// `None` for whoever waits for one particular answer, such as a terminal or an API client.
fn speaker(profile: &ProfileId, inbound: &Inbound) -> Option<Speaker> {
    let Conversation { kind, id, thread } = &inbound.conversation;
    matches!(kind, ConversationKind::Direct | ConversationKind::Channel).then(|| Speaker {
        profile: profile.clone(),
        chat: id.clone(),
        thread: thread.clone(),
        principal: inbound.principal.clone(),
    })
}

/// A chat request on its way to the store.
pub(super) struct Note {
    speaker: Speaker,
    request: RequestId,
    said: Said,
}

struct Recent {
    note: Note,
    run: RunId,
    at: Instant,
    /// The follow-up that took it over; only its redelivery may do so again.
    taken_by: Option<RequestId>,
}

struct State {
    recent: Vec<Recent>,
    /// Redeliveries must neither take over nor be taken over a second time.
    seen: Bounded<(ProfileId, RequestId)>,
    taken: Bounded<RunId>,
}

pub struct FollowUps {
    runs: Arc<dyn RunStore>,
    admin: Arc<dyn RunAdmin>,
    state: Mutex<State>,
}

fn said(inbound: &Inbound) -> Said {
    let images = inbound.body["images"].as_array().cloned();
    Said {
        text: inbound.body["text"].as_str().unwrap_or_default().to_owned(),
        images: images.unwrap_or_default(),
        attachments: inbound.attachments.clone(),
        called: inbound.event == Event::Message,
    }
}

/// Points the file labels of `text` at the new positions of its images.
fn renumber(text: &str, position: impl Fn(usize) -> usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(LABEL) {
        let (before, after) = rest.split_at(at + LABEL.len());
        let digits = after.bytes().take_while(u8::is_ascii_digit).count();
        out.push_str(before);
        match after[..digits].parse::<usize>() {
            Ok(number) => out.push_str(&position(number).to_string()),
            Err(_) => out.push_str(&after[..digits]),
        }
        rest = &after[digits..];
    }
    out.push_str(rest);
    out
}

/// The request with everything `earlier` said in front, or `None` when that is too much for one request.
fn joined(earlier: &Said, inbound: &Inbound, limits: &Limits) -> Option<(Value, Vec<String>)> {
    let own = said(inbound);
    let mut images = earlier.images.clone();
    // A follow-up without an image of its own already brought the ones posted just before it.
    images.extend(
        own.images
            .iter()
            .filter(|image| !earlier.images.contains(image))
            .cloned(),
    );
    if images.len() > MAX_IMAGES_PER_TURN {
        return None;
    }
    let position = |number: usize| {
        let image = number.checked_sub(1).and_then(|n| own.images.get(n));
        image
            .and_then(|image| images.iter().position(|kept| kept == image))
            .map_or(number, |at| at + 1)
    };
    let mut body = inbound.body.clone();
    body["text"] = json!(format!("{}\n{}", earlier.text, renumber(&own.text, position)).trim());
    if !images.is_empty() {
        body["images"] = json!(images);
    }
    let mut attachments = own.attachments;
    for item in &earlier.attachments {
        if !attachments.contains(item) {
            attachments.push(item.clone());
        }
    }
    (body.to_string().len() <= limits.body_bytes && attachments.len() <= limits.attachments)
        .then_some((body, attachments))
}

impl FollowUps {
    pub(super) fn new(runs: Arc<dyn RunStore>, admin: Arc<dyn RunAdmin>) -> Self {
        Self {
            runs,
            admin,
            state: Mutex::new(State {
                recent: Vec::new(),
                seen: Bounded::new(REMEMBERED),
                taken: Bounded::new(REMEMBERED),
            }),
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The run was ended because a follow-up took it over, so nobody needs to hear of it.
    pub(crate) fn took(&self, run: &RunId) -> bool {
        self.state().taken.contains(run)
    }

    /// The run answers a message that called the bot, itself or through the request it took over.
    pub(crate) fn called(&self, run: &RunId) -> bool {
        let state = self.state();
        state
            .recent
            .iter()
            .any(|recent| recent.run == *run && recent.note.said.called)
    }

    /// Takes over the speaker's previous request if it is still open and nothing came of it.
    pub(super) async fn join(&self, profile: &ProfileId, inbound: &mut Inbound, limits: &Limits) {
        let Some(speaker) = speaker(profile, inbound) else {
            return;
        };
        let (run, earlier, taken) = {
            let mut state = self.state();
            state.recent.retain(|recent| {
                let keep = if recent.taken_by.is_some() {
                    KEEP_TAKEN
                } else {
                    WITHIN
                };
                recent.at.elapsed() < keep
            });
            if state
                .seen
                .contains(&(profile.clone(), inbound.request.clone()))
            {
                return;
            }
            let mut recent = state.recent.iter().rev();
            let Some(last) = recent.find(|recent| recent.note.speaker == speaker) else {
                return;
            };
            if last
                .taken_by
                .as_ref()
                .is_some_and(|by| *by != inbound.request)
            {
                return;
            }
            let taken = last.taken_by.is_some();
            (last.run.clone(), last.note.said.clone(), taken)
        };
        let Some((body, attachments)) = joined(&earlier, inbound, limits) else {
            return;
        };
        if !taken && !self.take(&speaker, &run, &inbound.request).await {
            return;
        }
        (inbound.body, inbound.attachments) = (body, attachments);
        if earlier.called {
            inbound.event = Event::Message;
        }
    }

    async fn take(&self, speaker: &Speaker, run: &RunId, by: &RequestId) -> bool {
        let progress = async || {
            let found = self.runs.progress(speaker.profile.clone(), run.clone());
            found.await.ok().flatten()
        };
        if !progress().await.is_some_and(|now| {
            !(now.state.is_final() || now.acted || now.waiting_approval || now.cancel_requested)
        }) {
            return false;
        }
        // Marked first, so whoever watches the run knows why it ended.
        self.state().taken.insert(run.clone());
        let cancel = self.admin.cancel(
            speaker.profile.clone(),
            run.clone(),
            speaker.principal.clone(),
            "joined_by_follow_up".into(),
        );
        let cancelled = cancel.await.is_ok();
        // It may have been answered just before.
        let open = cancelled
            && progress().await.is_some_and(|now| {
                !matches!(now.state, RunState::Succeeded | RunState::Dead) && !now.acted
            });
        let mut state = self.state();
        if !open {
            state.taken.remove(run);
        } else if let Some(recent) = state.recent.iter_mut().find(|recent| recent.run == *run) {
            recent.taken_by = Some(by.clone());
        }
        open
    }

    pub(super) fn note(profile: &ProfileId, inbound: &Inbound) -> Option<Note> {
        speaker(profile, inbound).map(|speaker| Note {
            speaker,
            request: inbound.request.clone(),
            said: said(inbound),
        })
    }

    pub(super) fn remember(&self, note: Note, run: RunId) {
        let mut state = self.state();
        // A repeated delivery does not say what the first one joined.
        let first = (note.speaker.profile.clone(), note.request.clone());
        if !state.seen.insert(first) {
            return;
        }
        state
            .recent
            .retain(|recent| recent.note.speaker != note.speaker);
        state.recent.push(Recent {
            note,
            run,
            at: Instant::now(),
            taken_by: None,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn labels_follow_their_images_and_other_text_stays() {
        let text = "[Attachment: a.png · ref slack:home/F1 · shown as image 1 (reduced)] b shown as image x, shown as image 12";
        assert_eq!(
            renumber(text, |n| n + 2),
            "[Attachment: a.png · ref slack:home/F1 · shown as image 3 (reduced)] b shown as image x, shown as image 14"
        );
    }
}
