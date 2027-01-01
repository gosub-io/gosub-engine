use parking_lot::Mutex;
use std::collections::HashSet;
use std::sync::Arc;

/// Puts the question of `dns.remote.fallback = ask` to the user. The question is out once
/// [`AskFallback::ask`] returns; the answer goes to its [`FallbackReply`], at once or later.
pub trait AskFallback: Send + Sync {
    fn ask(&self, question: FallbackQuestion, reply: FallbackReply);

    /// The server answered again while a question was out, or the resolver was replaced and its
    /// last lookup ended: its reply is no longer wanted, see [`FallbackReply::wanted`]. Called
    /// after the reply stopped being wanted, under no lock of the resolver.
    fn withdrawn(&self) {}
}

/// Whether the system's resolver may look names up while the DoH or DoT server cannot be used.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct FallbackQuestion {
    /// The DoH or DoT server's name.
    pub server: String,
    /// The name the lookup that asks is for.
    pub host: String,
    pub reason: FallbackReason,
    /// A proxy is in use: the system's resolver would go past it.
    pub proxy: bool,
}

/// Why the DoH or DoT server cannot be used.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
pub enum FallbackReason {
    /// It does not answer, or does not take the connection.
    Unreachable,
    /// Its certificate was rejected: someone may be intercepting the connection, or a captive
    /// portal is.
    CertificateRejected,
}

/// What the user answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum FallbackAnswer {
    /// Every name, until the server answers again.
    UntilRecovered,
    /// The name of the question only, until the server answers again. Another name asks again.
    ThisName,
    /// No name, until the server answers again.
    Deny,
}

/// What the user said about the fallback, `ask` only. Forgotten when the server answers again.
/// An answer holds for the reason it was given for: an allow while the server could not be
/// reached does not cover a certificate it then shows and that is rejected.
#[derive(Default)]
pub(crate) struct Consent {
    /// The number of the question that is out.
    pub(super) asking: Option<u64>,
    /// Questions put so far, to number them.
    questions: u64,
    /// Names whose lookup failed while that question was out, oldest first: after "this name"
    /// the next is asked about.
    pub(super) waiting: Vec<(String, FallbackReason)>,
    pub(super) every_name: HashSet<FallbackReason>,
    pub(super) names: HashSet<(String, FallbackReason)>,
    pub(super) denied: HashSet<FallbackReason>,
}

/// The most names [`Consent::waiting`] holds. A lookup of a name past it fails as with `off`,
/// so it does not wait for an answer that will not ask about it.
pub(super) const MOST_WAITING: usize = 64;

impl Consent {
    pub(super) fn forget(&mut self) {
        *self = Consent {
            questions: self.questions,
            ..Consent::default()
        };
    }

    pub(super) fn given(&self) -> bool {
        self.asking.is_some() || !self.every_name.is_empty() || !self.denied.is_empty() || !self.names.is_empty()
    }

    /// Whether the user allowed the fallback for `host` for `reason`.
    pub(super) fn allows(&self, host: &str, reason: FallbackReason) -> bool {
        self.every_name.contains(&reason) || self.names.contains(&(host.to_string(), reason))
    }

    /// Whether the user answered about `host` for `reason` already.
    pub(super) fn answered(&self, host: &str, reason: FallbackReason) -> bool {
        self.allows(host, reason) || self.denied.contains(&reason)
    }

    /// Records that the question about `host` goes out; put it with [`Question::put`] once the
    /// lock is let go, as the asker may answer at once.
    pub(super) fn asked(
        &mut self,
        shared: &Arc<Mutex<Consent>>,
        question: &Arc<Question>,
        host: String,
        reason: FallbackReason,
    ) -> FallbackReply {
        self.questions += 1;
        self.asking = Some(self.questions);
        FallbackReply {
            consent: Arc::downgrade(shared),
            question: Arc::downgrade(question),
            number: self.questions,
            host,
            reason,
            answered: false,
        }
    }
}

/// What goes into every question of one resolver.
pub(super) struct Question {
    pub(super) ask: Arc<dyn AskFallback>,
    pub(super) server: String,
    pub(super) proxy: bool,
}

impl Question {
    pub(super) fn put(&self, reply: FallbackReply) {
        let question = FallbackQuestion {
            server: self.server.clone(),
            host: reply.host.clone(),
            reason: reply.reason,
            proxy: self.proxy,
        };
        self.ask.ask(question, reply);
    }
}

/// Where the answer to one question goes. Taken at once, so a lookup made after
/// [`FallbackReply::answer`] returns sees it. Dropped without an answer, it answers
/// [`FallbackAnswer::Deny`]: nobody is left to ask.
pub struct FallbackReply {
    /// Weak: a resolver that was replaced lets its consent go, and the question with it.
    consent: std::sync::Weak<Mutex<Consent>>,
    /// Weak too: an asker that keeps its replies would keep itself through the question.
    question: std::sync::Weak<Question>,
    /// Which question this answers; see [`Consent::asking`].
    number: u64,
    host: String,
    reason: FallbackReason,
    answered: bool,
}

impl FallbackReply {
    /// Whether the resolver still waits for this answer. It stops when the server answered
    /// again or the resolver was replaced; the question can be taken away then.
    pub fn wanted(&self) -> bool {
        self.consent
            .upgrade()
            .is_some_and(|consent| consent.lock().asking == Some(self.number))
    }

    pub fn answer(mut self, answer: FallbackAnswer) {
        self.answered = true;
        self.take(answer);
    }

    fn take(&self, answer: FallbackAnswer) {
        let Some(shared) = self.consent.upgrade() else { return };
        let next = {
            let mut consent = shared.lock();
            if consent.asking != Some(self.number) {
                return;
            }
            log::info!("dns: the user answered {answer:?} to the fallback for {}", self.host);
            consent.asking = None;
            match answer {
                FallbackAnswer::UntilRecovered => {
                    consent.every_name.insert(self.reason);
                }
                FallbackAnswer::ThisName => {
                    consent.names.insert((self.host.clone(), self.reason));
                }
                FallbackAnswer::Deny => {
                    consent.denied.insert(self.reason);
                }
            }
            let waiting = std::mem::take(&mut consent.waiting);
            consent.waiting = waiting
                .into_iter()
                .filter(|(name, reason)| !consent.answered(name, *reason))
                .collect();
            let question = self.question.upgrade();
            match question {
                Some(question) if !consent.waiting.is_empty() => {
                    let (next, reason) = consent.waiting.remove(0);
                    Some((consent.asked(&shared, &question, next, reason), question))
                }
                _ => None,
            }
        };
        if let Some((reply, question)) = next {
            question.put(reply);
        }
    }
}

impl Drop for FallbackReply {
    fn drop(&mut self) {
        if !self.answered {
            self.take(FallbackAnswer::Deny);
        }
    }
}

impl std::fmt::Debug for FallbackReply {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("FallbackReply")
            .field("host", &self.host)
            .finish_non_exhaustive()
    }
}
