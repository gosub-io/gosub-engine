//! The question `dns.remote.fallback = ask` puts to the user: may the system's resolver look
//! names up while the DoH or DoT server cannot be used. One question for the engine, not per
//! tab: the resolver knows the zone at most, not the tab. The embedder answers it with
//! [`GosubEngine::answer_dns_fallback`](crate::GosubEngine::answer_dns_fallback); an allow starts
//! each navigation that failed waiting for it again.

use crate::engine::events::EngineEvent;
use crate::engine::types::{EventChannel, NavigationId, TabMessage};
use crate::tab::TabId;
use gosub_dns::{AskFallback, FallbackQuestion, FallbackReply, FALLBACK_PENDING};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::mpsc;

pub use gosub_dns::{FallbackAnswer as DnsFallbackAnswer, FallbackReason as DnsFallbackReason};

/// The most names [`State::pending`] holds, and [`State::allowed`]. Far past one outage's worth
/// of names a user waits on; the network process fills it too.
const MOST_PENDING: usize = 256;

/// The questions out, the names that wait for them, and the tabs to start again on an allow.
#[derive(Default)]
pub(crate) struct DnsFallbackPrompt {
    /// The embedder answers the question ([`GosubEngine::set_dns_fallback_prompt`](crate::GosubEngine::set_dns_fallback_prompt)).
    enabled: AtomicBool,
    /// The names of the proxies DNS queries may go through. While the question is about one of
    /// them, the lookup of any other name may wait for its answer.
    proxies: Mutex<HashSet<String>>,
    state: Mutex<State>,
}

/// A question's server and reason. An answer covers the questions out with the same, and a
/// lookup waits for the one of its own resolver.
type Group = (String, DnsFallbackReason);

#[derive(Default)]
struct State {
    /// The questions out, the first one the embedder was told about. More than one only when
    /// two resolvers ask (this process and the network process, or one built since), or after
    /// an answer for one name.
    open: Vec<Open>,
    /// The token of the last question taken.
    last_token: u64,
    /// Names a lookup failed on with `FallbackPending`, with the groups such lookups wait for,
    /// the newest last. More than one when two resolvers looked the name up.
    pending: HashMap<String, Vec<Group>>,
    /// Tabs whose navigation failed on one of those names.
    failed: HashMap<TabId, Failed>,
    /// Names an allow let through. A navigation whose failure on one comes in after the answer
    /// is started again at once, once: a lookup that still waits does not start it over and
    /// over. The next allow counts anew.
    allowed: HashMap<String, Allowed>,
    /// The group of the last answer, when that let every name through and no question was put
    /// since: a name whose lookup noted itself only after that answer counts as allowed too.
    every_name: Option<Group>,
    /// The token of the newest question whose answer set `every_name`. The answer to an older
    /// one, still on its way to the resolvers meanwhile, leaves it alone.
    every_name_by: u64,
    /// Groups whose answer is on its way to the resolvers, with the names asked about. Their
    /// names still wait until it is taken: a navigation started again before that would only
    /// fail again.
    applying: Vec<Applying>,
}

/// An answer on its way to the resolvers.
struct Applying {
    /// Of the question answered.
    token: u64,
    group: Group,
    names: Vec<String>,
}

/// A name an allow let through.
struct Allowed {
    /// Of the question allowed.
    group: Group,
    /// The tabs started again for it since.
    started: HashSet<TabId>,
}

/// A navigation that failed waiting for the answer.
struct Failed {
    /// The name it waited on.
    name: String,
    /// The question it waits for.
    group: Group,
    /// Weak, so a closed tab is not kept.
    tab: FailedTab,
}

/// A tab, and its navigation that failed.
#[derive(Clone)]
pub(crate) struct FailedTab {
    pub(crate) nav_id: NavigationId,
    pub(crate) tx: mpsc::WeakSender<TabMessage>,
}

/// Where the answer to a question goes: a resolver in this process, or one in the network
/// process.
pub(crate) trait Reply: Send {
    /// Whether the resolver still waits for the answer.
    fn wanted(&self) -> bool;
    /// Taken before this returns, so a lookup made after it sees the answer.
    fn answer(self: Box<Self>, answer: DnsFallbackAnswer);
}

impl Reply for FallbackReply {
    fn wanted(&self) -> bool {
        FallbackReply::wanted(self)
    }

    fn answer(self: Box<Self>, answer: DnsFallbackAnswer) {
        FallbackReply::answer(*self, answer);
    }
}

struct Open {
    token: u64,
    question: FallbackQuestion,
    reply: Box<dyn Reply>,
}

impl Open {
    fn group(&self) -> Group {
        (self.question.server.clone(), self.question.reason)
    }

    /// The name asked about, as the resolver saw it.
    fn name(&self) -> String {
        name_of(&self.question.host).unwrap_or_else(|| self.question.host.clone())
    }

    fn told(&self) -> DnsFallbackQuestion {
        DnsFallbackQuestion {
            token: self.token,
            server: self.question.server.clone(),
            host: self.question.host.clone(),
            reason: self.question.reason,
            proxy: self.question.proxy,
        }
    }
}

/// The question [`EngineEvent::DnsFallbackAsked`] tells the embedder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DnsFallbackQuestion {
    /// Goes back with the answer, so an answer meant for a question that is gone does not
    /// answer the next one.
    pub token: u64,
    /// The DoH or DoT server.
    pub server: String,
    /// The host whose lookup asked; an answer for one name is for this one.
    pub host: String,
    /// `CertificateRejected` deserves a warning: someone may be intercepting the connection,
    /// though a captive portal does the same.
    pub reason: DnsFallbackReason,
    /// A proxy is in use: the system's resolver would go past it.
    pub proxy: bool,
}

impl DnsFallbackPrompt {
    /// Adds the hosts of the proxies the DNS queries of a new resolver may go through. Those of
    /// the one before stay: the network process keeps the proxies it was started with.
    pub(crate) fn add_proxies(&self, hosts: &[String]) {
        self.proxies
            .lock()
            .extend(hosts.iter().filter_map(|host| name_of(host)));
    }

    /// Whether `name` is that of such a proxy.
    pub(crate) fn is_proxy(&self, name: &str) -> bool {
        self.proxies.lock().contains(name)
    }

    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::SeqCst);
    }

    pub(crate) fn enabled(&self) -> bool {
        self.enabled.load(Ordering::SeqCst)
    }

    /// Puts `question` to the embedder, unless one is out already; the answer goes to
    /// `reply`. Without a prompt `reply` comes back, for the caller to answer no.
    pub(crate) fn ask(
        &self,
        question: FallbackQuestion,
        reply: Box<dyn Reply>,
        events: &EventChannel,
    ) -> Result<(), Box<dyn Reply>> {
        if !self.enabled() {
            return Err(reply);
        }
        let mut state = self.state.lock();
        state.drop_unwanted(events);
        state.last_token += 1;
        let token = state.last_token;
        state.open.push(Open { token, question, reply });
        if state.open.len() == 1 {
            state.every_name = None;
            state.tell(events);
        }
        Ok(())
    }

    /// The question the embedder was told about, if it is still out.
    pub(crate) fn question(&self, events: &EventChannel) -> Option<DnsFallbackQuestion> {
        let mut state = self.state.lock();
        state.drop_unwanted(events);
        state.open.first().map(Open::told)
    }

    /// The embedder's answer to the question with `token`. It goes to that question, and to
    /// the others out that ask the same (same server and reason, and for `ThisName` the same
    /// name); the rest are told one by one. An answer to a question that is no longer out is
    /// dropped. An allow starts the navigations that failed waiting for it again: every one,
    /// or for one name those that failed on it; for a proxy's name also every one, as their
    /// lookups go through the proxy. The resolvers have the answer before that.
    pub(crate) fn answer(&self, token: u64, answer: DnsFallbackAnswer, events: &EventChannel) {
        let mut state = self.state.lock();
        state.drop_unwanted(events);
        if state.open.first().map(|open| open.token) != Some(token) {
            log::debug!("dns: an answer to a fallback question that is not out");
            return;
        }
        let told = state.open.remove(0);
        let group = told.group();
        let host = told.question.host.clone();
        let every_name = answer == DnsFallbackAnswer::UntilRecovered
            || (answer == DnsFallbackAnswer::ThisName && self.is_proxy(&told.name()));
        let same = |open: &Open| {
            open.group() == group && (answer != DnsFallbackAnswer::ThisName || open.question.host == host)
        };
        let (mut answered, open): (Vec<Open>, Vec<Open>) = std::mem::take(&mut state.open).into_iter().partition(same);
        answered.insert(0, told);
        state.open = open;
        let hosts: Vec<String> = answered.iter().map(Open::name).collect();
        state.applying.push(Applying {
            token,
            group: group.clone(),
            names: hosts.clone(),
        });
        if !state.open.is_empty() {
            state.tell(events);
        }
        // Not under the lock: a resolver asks about the next name that waited from here.
        drop(state);
        for open in answered {
            open.reply.answer(answer);
        }
        // The resolvers have the answer: what waited for it may go now.
        let mut state = self.state.lock();
        state.applying.retain(|applying| applying.token != token);
        let only = (answer == DnsFallbackAnswer::ThisName && !every_name).then_some(host.as_str());
        let allow = answer != DnsFallbackAnswer::Deny;
        let retry = state.settle(&group, only, allow);
        if token > state.every_name_by {
            state.every_name_by = token;
            state.every_name = every_name.then(|| group.clone());
        }
        if every_name {
            // The names allowed before are allowed anew.
            state.allowed.values_mut().for_each(|allowed| allowed.started.clear());
        }
        if allow {
            // An embedder that answers from the event handler can be in before the lookup that
            // asked has noted its name.
            for name in hosts {
                state.allow(name, group.clone());
            }
        }
        drop(state);
        for failed in retry {
            retry_tab(failed.tab);
        }
    }

    /// A lookup of `host` failed with `FallbackPending`, waiting for the question with `server`
    /// and `reason`. Kept only while `server` has a question out: one for the other reason will
    /// do, as the resolver asks about this name after it.
    pub(crate) fn note_pending(&self, host: &str, server: &str, reason: DnsFallbackReason) {
        let Some(name) = name_of(host) else { return };
        let mut state = self.state.lock();
        if !state.asks(server) || (state.pending.len() >= MOST_PENDING && !state.pending.contains_key(&name)) {
            return;
        }
        let group = (server.to_string(), reason);
        let waits = state.pending.entry(name).or_default();
        waits.retain(|waits| *waits != group);
        waits.push(group);
    }

    /// The navigation of `tab_id` failed with `error`. When it failed on the lookup of a name
    /// that waits for the answer, this says true, and it is started again through `tab` on an
    /// allow; at once when the allow came in before the failure.
    pub(crate) fn note_failed(&self, tab_id: TabId, error: &str, tab: FailedTab) -> bool {
        let Some(name) = waited_on(error) else {
            return false;
        };
        let mut guard = self.state.lock();
        let state = &mut *guard;
        // The error does not say which question the lookup waits for: the newest one noted.
        let waits = state.pending.get(&name).and_then(|waits| waits.last()).cloned();
        if let Some(group) = state.every_name.clone() {
            if !state.allowed.contains_key(&name) {
                state.allow(name.clone(), group);
            }
        }
        // Before `pending`: a lookup that noted itself after the allow, with the next question
        // out by then, waits there for an answer that is not its own. Not with the same question
        // out about the name itself, or its answer on the way: that allow was for an earlier
        // outage. A lookup that waits for another question is started once too many here, as its
        // error looks the same; it waits for its own answer after that.
        if let Some(allowed) = state.allowed.get_mut(&name) {
            let group = &allowed.group;
            let asked = state
                .open
                .iter()
                .any(|open| open.group() == *group && open.name() == name)
                || state
                    .applying
                    .iter()
                    .any(|applying| applying.group == *group && applying.names.contains(&name));
            if !asked && allowed.started.insert(tab_id) {
                drop(guard);
                retry_tab(tab);
                return true;
            }
        }
        let Some(group) = waits else {
            return false;
        };
        state.failed.insert(tab_id, Failed { name, group, tab });
        true
    }

    /// `tab_id` navigates again, or closed: a failure it showed is not started again.
    pub(crate) fn forget(&self, tab_id: TabId) {
        self.state.lock().failed.remove(&tab_id);
    }

    /// How many tabs wait to be started again.
    #[cfg(test)]
    pub(crate) fn waiting_tabs(&self) -> usize {
        self.state.lock().failed.len()
    }

    /// The asker for a resolver in this process.
    pub(crate) fn asker(self: &Arc<Self>, events: EventChannel) -> Arc<dyn AskFallback> {
        Arc::new(Asker {
            prompt: Arc::downgrade(self),
            events: events.downgrade(),
        })
    }
}

impl State {
    /// Whether `server` has a question out, or an answer to one on its way.
    fn asks(&self, server: &str) -> bool {
        self.open.iter().any(|open| open.question.server == server)
            || self.applying.iter().any(|applying| applying.group.0 == server)
    }

    /// Drops the questions the resolver no longer waits for: the server answered again, or the
    /// resolver was replaced. A group with none left no longer holds its names back, nor does
    /// one the resolver had still to ask about.
    fn drop_unwanted(&mut self, events: &EventChannel) {
        let first = self.open.first().map(|open| open.token);
        let (open, gone): (Vec<Open>, Vec<Open>) = std::mem::take(&mut self.open)
            .into_iter()
            .partition(|open| open.reply.wanted());
        self.open = open;
        if gone.is_empty() {
            return;
        }
        for open in &gone {
            let group = open.group();
            if !self.open.iter().any(|open| open.group() == group)
                && !self.applying.iter().any(|applying| applying.group == group)
            {
                self.settle(&group, None, false);
            }
            if !self.asks(&group.0) {
                for reason in [DnsFallbackReason::Unreachable, DnsFallbackReason::CertificateRejected] {
                    self.settle(&(group.0.clone(), reason), None, false);
                }
            }
        }
        if self.open.first().map(|open| open.token) != first {
            self.tell(events);
        }
    }

    /// `group` no longer holds back its names, or only the name `only`. The failed navigations
    /// that waited for it on such a name are let go; returned to start again with `allow`, and
    /// the name kept in `allowed`. A name with a question of its own out, or the answer to it on
    /// its way, waits for that.
    fn settle(&mut self, group: &Group, only: Option<&str>, allow: bool) -> Vec<Failed> {
        let mut freed = HashSet::new();
        let mut asked: Vec<String> = self
            .open
            .iter()
            .filter(|open| open.group() == *group)
            .map(Open::name)
            .collect();
        let applying = self.applying.iter().filter(|applying| applying.group == *group);
        asked.extend(applying.flat_map(|applying| applying.names.iter().cloned()));
        self.pending.retain(|name, waits| {
            if only.is_some_and(|only| only != name) || asked.contains(name) {
                return true;
            }
            if waits.contains(group) {
                freed.insert(name.clone());
            }
            waits.retain(|waits| waits != group);
            !waits.is_empty()
        });
        let tabs: Vec<TabId> = self
            .failed
            .iter()
            .filter(|(_, failed)| failed.group == *group && freed.contains(&failed.name))
            .map(|(tab, _)| *tab)
            .collect();
        let failed: Vec<Failed> = tabs.iter().filter_map(|tab| self.failed.remove(tab)).collect();
        if !allow {
            return Vec::new();
        }
        if self.allowed.len() + freed.len() > MOST_PENDING {
            self.allowed.clear();
        }
        for name in freed {
            self.allow(name, group.clone());
        }
        failed
    }

    /// Full, the old names go: a name just allowed is never refused.
    fn allow(&mut self, name: String, group: Group) {
        if self.allowed.len() >= MOST_PENDING && !self.allowed.contains_key(&name) {
            self.allowed.clear();
        }
        let started = HashSet::new();
        self.allowed.insert(name, Allowed { group, started });
    }

    /// Tells the embedder about the first question out.
    fn tell(&self, events: &EventChannel) {
        if let Some(open) = self.open.first() {
            let _ = events.send(EngineEvent::DnsFallbackAsked(open.told()));
        }
    }
}

/// Tells a tab to start its failed navigation again; from a task when there is a runtime, as
/// the tab may be the caller.
fn retry_tab(tab: FailedTab) {
    let message = TabMessage::RetryAfterDnsFallback(tab.nav_id);
    let Some(tab) = tab.tx.upgrade() else { return };
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) => {
            runtime.spawn(async move {
                let _ = tab.send(message).await;
            });
        }
        Err(_) => {
            if tab.try_send(message).is_err() {
                log::warn!("dns: a tab whose navigation waited for the fallback could not be told");
            }
        }
    }
}

/// The name as the resolver saw it, so a host spelled another way in a URL still matches.
fn name_of(host: &str) -> Option<String> {
    match gosub_dns::Host::parse(host) {
        Ok(gosub_dns::Host::Name(name)) => Some(name.as_str().to_string()),
        _ => None,
    }
}

/// The name whose lookup failed waiting for the answer, read from a failed navigation's error.
/// The engine words that failure itself, for the host (`net::ssrf`, `socket.rs`) or the proxy
/// (`socket.rs`), and the error reaches the tab only as text.
// TODO(GOS-996): read the name from a DNS failure kind on sonar's error, not from the text.
pub(crate) fn waited_on(error: &str) -> Option<String> {
    let reason = format!(" did not resolve: {FALLBACK_PENDING}");
    let at = error.find(&reason)?;
    let (before, name) = error[..at].rsplit_once(' ')?;
    if !(before.ends_with("host") || before.ends_with("proxy")) {
        return None;
    }
    // A proxy is named with its port.
    let name = match name.rsplit_once(':') {
        Some((name, port)) if port.parse::<u16>().is_ok() => name,
        _ => name,
    };
    name_of(name)
}

/// Asks through the engine's prompt, from a resolver in this process. Weak: a question out
/// holds its resolver's asker, and the prompt holds the question.
struct Asker {
    prompt: std::sync::Weak<DnsFallbackPrompt>,
    events: tokio::sync::broadcast::WeakSender<EngineEvent>,
}

impl AskFallback for Asker {
    fn ask(&self, question: FallbackQuestion, reply: FallbackReply) {
        let reply: Box<dyn Reply> = Box::new(reply);
        let refused = match (self.prompt.upgrade(), self.events.upgrade()) {
            (Some(prompt), Some(events)) => prompt.ask(question, reply, &events).err(),
            _ => Some(reply),
        };
        if let Some(reply) = refused {
            reply.answer(DnsFallbackAnswer::Deny);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::broadcast;

    fn question(host: &str) -> FallbackQuestion {
        FallbackQuestion {
            server: "dns.test".to_string(),
            host: host.to_string(),
            reason: DnsFallbackReason::Unreachable,
            proxy: true,
        }
    }

    /// A resolver's end of one question: what it was answered, and whether it still waits.
    #[derive(Clone, Default)]
    struct Resolver {
        answered: Arc<Mutex<Vec<DnsFallbackAnswer>>>,
        gone: Arc<AtomicBool>,
    }

    impl Resolver {
        fn reply(&self) -> Box<dyn Reply> {
            Box::new(self.clone())
        }

        fn answered(&self) -> Vec<DnsFallbackAnswer> {
            self.answered.lock().clone()
        }
    }

    impl Reply for Resolver {
        fn wanted(&self) -> bool {
            !self.gone.load(Ordering::SeqCst)
        }

        fn answer(self: Box<Self>, answer: DnsFallbackAnswer) {
            self.answered.lock().push(answer);
        }
    }

    fn asked(events: &mut broadcast::Receiver<EngineEvent>) -> Vec<String> {
        let mut hosts = Vec::new();
        while let Ok(event) = events.try_recv() {
            if let EngineEvent::DnsFallbackAsked(question) = event {
                hosts.push(question.host);
            }
        }
        hosts
    }

    /// A prompt that takes questions, the event bus it tells them on, and a receiver.
    fn enabled() -> (DnsFallbackPrompt, EventChannel, broadcast::Receiver<EngineEvent>) {
        let (events, rx) = broadcast::channel(8);
        let prompt = DnsFallbackPrompt::default();
        prompt.set_enabled(true);
        (prompt, events, rx)
    }

    /// Asks about `host` for a resolver nobody looks at again.
    fn ask(prompt: &DnsFallbackPrompt, host: &str, events: &EventChannel) {
        assert!(prompt.ask(question(host), Resolver::default().reply(), events).is_ok());
    }

    /// Asks about `host` for a resolver of `server`.
    fn ask_for(prompt: &DnsFallbackPrompt, host: &str, server: &str, events: &EventChannel) -> Resolver {
        let (resolver, mut question) = (Resolver::default(), question(host));
        question.server = server.to_string();
        assert!(prompt.ask(question, resolver.reply(), events).is_ok());
        resolver
    }

    /// A lookup of `host` waits for the question of `dns.test`.
    fn note(prompt: &DnsFallbackPrompt, host: &str) {
        note_for(prompt, host, "dns.test");
    }

    fn note_for(prompt: &DnsFallbackPrompt, host: &str, server: &str) {
        prompt.note_pending(host, server, DnsFallbackReason::Unreachable);
    }

    /// Answers the question out, as an embedder that saw its event does.
    fn answer_out(prompt: &DnsFallbackPrompt, answer: DnsFallbackAnswer, events: &EventChannel) {
        let token = prompt.question(events).expect("a question is out").token;
        prompt.answer(token, answer, events);
    }

    /// A tab's own end of its channel, with the navigation that fails in it.
    struct Tab {
        nav_id: NavigationId,
        tx: mpsc::Sender<TabMessage>,
    }

    impl Tab {
        fn downgrade(&self) -> FailedTab {
            FailedTab {
                nav_id: self.nav_id,
                tx: self.tx.downgrade(),
            }
        }
    }

    fn tab() -> (TabId, Tab, mpsc::Receiver<TabMessage>) {
        let (tx, rx) = mpsc::channel(4);
        let nav_id = NavigationId::new();
        (TabId::new(), Tab { nav_id, tx }, rx)
    }

    /// The error a navigation to `host` gets when its lookup waits for the answer.
    fn waiting(host: &str) -> String {
        format!("connection failed: host {host} did not resolve: {}", FALLBACK_PENDING)
    }

    /// Whether the tab was told to start its failed navigation again. The command is sent from
    /// a task: give it a turn.
    async fn retried(rx: &mut mpsc::Receiver<TabMessage>) -> bool {
        tokio::task::yield_now().await;
        tokio::time::timeout(std::time::Duration::from_millis(100), rx.recv())
            .await
            .is_ok_and(|message| matches!(message, Some(TabMessage::RetryAfterDnsFallback(_))))
    }

    /// The tab is told which navigation to start again when the allow came in before it failed.
    #[tokio::test]
    async fn the_tab_is_told_which_navigation_failed() {
        let (prompt, events, _rx) = enabled();
        ask(&prompt, "a.test", &events);
        answer_out(&prompt, DnsFallbackAnswer::UntilRecovered, &events);
        let (tab_id, tx, mut rx) = tab();
        assert!(prompt.note_failed(tab_id, &waiting("a.test"), tx.downgrade()));
        let told = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv()).await;
        assert!(
            matches!(told, Ok(Some(TabMessage::RetryAfterDnsFallback(nav_id))) if nav_id == tx.nav_id),
            "{told:?}"
        );
    }

    /// Without a prompt the question is not taken, and the embedder hears nothing.
    #[tokio::test]
    async fn without_a_prompt_the_answer_is_no() {
        let (events, mut rx) = broadcast::channel(8);
        let prompt = DnsFallbackPrompt::default();
        let resolver = Resolver::default();
        assert!(prompt.ask(question("a.test"), resolver.reply(), &events).is_err());
        assert!(resolver.answered().is_empty());
        assert!(asked(&mut rx).is_empty());
    }

    /// The event carries the question; a second question while the first is out is told
    /// after the first is answered, not before.
    #[tokio::test]
    async fn one_question_is_told_at_a_time() {
        let (prompt, events, mut rx) = enabled();
        let (first, second) = (Resolver::default(), Resolver::default());
        assert!(prompt.ask(question("a.test"), first.reply(), &events).is_ok());
        assert!(prompt.ask(question("b.test"), second.reply(), &events).is_ok());
        let mut told = Vec::new();
        while let Ok(event) = rx.try_recv() {
            told.push(event);
        }
        assert!(
            matches!(
                &told[..],
                [EngineEvent::DnsFallbackAsked(DnsFallbackQuestion { token: 1, server, host, reason: DnsFallbackReason::Unreachable, proxy: true })]
                    if server == "dns.test" && host == "a.test"
            ),
            "{told:?}"
        );
        answer_out(&prompt, DnsFallbackAnswer::ThisName, &events);
        assert_eq!(first.answered(), [DnsFallbackAnswer::ThisName]);
        assert_eq!(asked(&mut rx), ["b.test"]);
        answer_out(&prompt, DnsFallbackAnswer::Deny, &events);
        assert_eq!(second.answered(), [DnsFallbackAnswer::Deny]);
    }

    /// An allow until the server is back starts again every navigation that failed on a name
    /// that waited; one for a name only those that failed on that name; a no none.
    #[tokio::test]
    async fn an_allow_starts_the_navigations_that_waited_again() {
        let (events, _rx) = broadcast::channel(8);
        for answer in [
            DnsFallbackAnswer::UntilRecovered,
            DnsFallbackAnswer::ThisName,
            DnsFallbackAnswer::Deny,
        ] {
            let prompt = DnsFallbackPrompt::default();
            prompt.set_enabled(true);
            ask(&prompt, "a.test", &events);
            note(&prompt, "a.test");
            note(&prompt, "b.test");
            let (a, a_tx, mut a_rx) = tab();
            let (b, b_tx, mut b_rx) = tab();
            let (other, other_tx, mut other_rx) = tab();
            // Spelled as a URL may: the host still matches the name looked up.
            assert!(prompt.note_failed(a, &waiting("A.Test"), a_tx.downgrade()));
            assert!(prompt.note_failed(b, &waiting("b.test"), b_tx.downgrade()));
            // Failed on a name that did not wait for the answer.
            assert!(!prompt.note_failed(other, &waiting("c.test"), other_tx.downgrade()));
            answer_out(&prompt, answer, &events);
            let got = (
                retried(&mut a_rx).await,
                retried(&mut b_rx).await,
                retried(&mut other_rx).await,
            );
            let want = match answer {
                DnsFallbackAnswer::UntilRecovered => (true, true, false),
                DnsFallbackAnswer::ThisName => (true, false, false),
                DnsFallbackAnswer::Deny => (false, false, false),
            };
            assert_eq!(got, want, "{answer:?}");
        }
    }

    /// "This name" for a proxy's name lets the pages through whose lookups go through that
    /// proxy: they start again, also one whose failure comes in after the answer. Not a page
    /// with a question of its own out, and not on a no.
    #[tokio::test]
    async fn an_allow_for_a_proxys_name_starts_every_page_again() {
        let (events, _rx) = broadcast::channel(8);
        for answer in [DnsFallbackAnswer::ThisName, DnsFallbackAnswer::Deny] {
            let prompt = DnsFallbackPrompt::default();
            prompt.add_proxies(&["Proxy.Test".to_string(), "192.0.2.1".to_string()]);
            prompt.add_proxies(&["later.test".to_string()]);
            prompt.set_enabled(true);
            ask(&prompt, "proxy.test", &events);
            ask(&prompt, "asked.test", &events);
            note(&prompt, "page.test");
            note(&prompt, "asked.test");
            let (page, page_tx, mut page_rx) = tab();
            let (asked, asked_tx, mut asked_rx) = tab();
            let (late, late_tx, mut late_rx) = tab();
            assert!(prompt.note_failed(page, &waiting("page.test"), page_tx.downgrade()));
            assert!(prompt.note_failed(asked, &waiting("asked.test"), asked_tx.downgrade()));
            answer_out(&prompt, answer, &events);
            let allowed = answer == DnsFallbackAnswer::ThisName;
            assert_eq!(retried(&mut page_rx).await, allowed, "{answer:?}");
            assert!(!retried(&mut asked_rx).await, "{answer:?}");
            assert_eq!(
                prompt.note_failed(late, &waiting("late.test"), late_tx.downgrade()),
                allowed
            );
            assert_eq!(retried(&mut late_rx).await, allowed, "{answer:?}");
        }
    }

    /// Does `then` while the resolver takes the answer.
    struct Meanwhile<F>(F);

    impl<F: FnOnce() + Send> Reply for Meanwhile<F> {
        fn wanted(&self) -> bool {
            true
        }

        fn answer(self: Box<Self>, _answer: DnsFallbackAnswer) {
            (self.0)();
        }
    }

    /// The proxy's name is allowed while the answer for a page is on its way to its resolver:
    /// the page starts again once that is there, not before, and once.
    #[tokio::test]
    async fn a_page_waits_for_its_own_answer_to_arrive() {
        let (prompt, events, _rx) = enabled();
        prompt.add_proxies(&["proxy.test".to_string()]);
        let prompt = Arc::new(prompt);
        let waiting_then = Arc::new(Mutex::new(None));
        let meanwhile = {
            let (prompt, events, seen) = (Arc::clone(&prompt), events.clone(), Arc::clone(&waiting_then));
            Meanwhile(move || {
                answer_out(&prompt, DnsFallbackAnswer::ThisName, &events);
                *seen.lock() = Some(prompt.waiting_tabs());
            })
        };
        assert!(prompt.ask(question("page.test"), Box::new(meanwhile), &events).is_ok());
        ask(&prompt, "proxy.test", &events);
        note(&prompt, "page.test");
        let (page, tx, mut rx) = tab();
        assert!(prompt.note_failed(page, &waiting("page.test"), tx.downgrade()));
        answer_out(&prompt, DnsFallbackAnswer::ThisName, &events);
        assert_eq!(*waiting_then.lock(), Some(1), "started before its answer arrived");
        assert!(retried(&mut rx).await);
        assert!(!retried(&mut rx).await);
        assert!(prompt.state.lock().applying.is_empty());
    }

    /// The proxy's name is allowed while the answer for a page is still on its way: a page that
    /// fails after both is started again, whatever its name. A no that comes later ends that.
    #[tokio::test]
    async fn an_older_answer_does_not_undo_the_one_for_the_proxy() {
        let (prompt, events, _rx) = enabled();
        prompt.add_proxies(&["proxy.test".to_string()]);
        let prompt = Arc::new(prompt);
        let nested = {
            let (prompt, events) = (Arc::downgrade(&prompt), events.clone());
            Meanwhile(move || {
                let prompt = prompt.upgrade().unwrap();
                assert_eq!(prompt.question(&events).unwrap().host, "proxy.test");
                answer_out(&prompt, DnsFallbackAnswer::ThisName, &events);
            })
        };
        assert!(prompt.ask(question("page.test"), Box::new(nested), &events).is_ok());
        ask(&prompt, "proxy.test", &events);
        answer_out(&prompt, DnsFallbackAnswer::ThisName, &events);

        let (late, late_tx, mut late_rx) = tab();
        assert!(prompt.note_failed(late, &waiting("late.test"), late_tx.downgrade()));
        assert!(retried(&mut late_rx).await);

        ask(&prompt, "other.test", &events);
        answer_out(&prompt, DnsFallbackAnswer::Deny, &events);
        let (denied, denied_tx, _denied_rx) = tab();
        assert!(!prompt.note_failed(denied, &waiting("denied.test"), denied_tx.downgrade()));
    }

    /// An allow for every name that arrives after a newer answer still allows the names from
    /// before anew: a tab started again for one of them is started again once more.
    #[tokio::test]
    async fn an_allow_that_arrives_late_still_counts_anew() {
        let (prompt, events, _rx) = enabled();
        let prompt = Arc::new(prompt);
        let (a, a_tx, mut a_rx) = tab();
        ask(&prompt, "a.test", &events);
        answer_out(&prompt, DnsFallbackAnswer::ThisName, &events);
        assert!(prompt.note_failed(a, &waiting("a.test"), a_tx.downgrade()));
        assert!(retried(&mut a_rx).await);

        let nested = {
            let (prompt, events) = (Arc::downgrade(&prompt), events.clone());
            Meanwhile(move || {
                let prompt = prompt.upgrade().unwrap();
                ask(&prompt, "other.test", &events);
                answer_out(&prompt, DnsFallbackAnswer::ThisName, &events);
            })
        };
        assert!(prompt.ask(question("page.test"), Box::new(nested), &events).is_ok());
        answer_out(&prompt, DnsFallbackAnswer::UntilRecovered, &events);
        assert!(prompt.note_failed(a, &waiting("a.test"), a_tx.downgrade()));
        assert!(retried(&mut a_rx).await);
    }

    /// Only a failure of the lookup of a waiting name counts: another error on that host does
    /// not, and the name is read from the error, so a redirect to it or a proxy named by it
    /// counts too.
    #[tokio::test]
    async fn the_name_comes_from_the_error() {
        let (prompt, events, _rx) = enabled();
        ask(&prompt, "a.test", &events);
        note(&prompt, "www.a.test");
        note(&prompt, "proxy.test");
        let (tab_id, tx, _rx) = tab();
        assert!(!prompt.note_failed(tab_id, "connection refused by www.a.test", tx.downgrade()));
        assert!(!prompt.note_failed(tab_id, "host www.a.test did not resolve: not found", tx.downgrade()));
        assert!(prompt.note_failed(tab_id, &waiting("www.a.test"), tx.downgrade()));
        let proxy = format!("the proxy proxy.test:1080 did not resolve: {}", FALLBACK_PENDING);
        assert!(prompt.note_failed(tab_id, &proxy, tx.downgrade()));
    }

    /// The text `waited_on` reads is the one the engine writes through the private-network
    /// policy (http); `socket.rs` tests its own.
    #[tokio::test]
    async fn the_error_the_engine_writes_names_the_host() {
        let dns: Arc<dyn gosub_dns::Resolver> =
            crate::net::fake_dns::FakeDns::failing(gosub_dns::ResolveError::FallbackPending {
                server: "dns.test".to_string(),
                reason: DnsFallbackReason::Unreachable,
            });
        let policy = crate::net::ssrf::ReachPolicy::new(dns, crate::net::ssrf::AddressSpace::Loopback);
        let http = gosub_sonar::DnsResolver::resolve(&policy, "Page.Test")
            .await
            .unwrap_err();
        assert_eq!(waited_on(&http.to_string()), Some("page.test".to_string()), "{http}");
    }

    /// A tab that navigated again since is not started again.
    #[tokio::test]
    async fn a_tab_that_navigated_again_is_not_started_again() {
        let (prompt, events, _rx) = enabled();
        ask(&prompt, "a.test", &events);
        note(&prompt, "a.test");
        let (a, a_tx, mut a_rx) = tab();
        assert!(prompt.note_failed(a, &waiting("a.test"), a_tx.downgrade()));
        prompt.forget(a);
        answer_out(&prompt, DnsFallbackAnswer::UntilRecovered, &events);
        assert!(!retried(&mut a_rx).await);
    }

    /// A question the resolver no longer waits for (the server answered again, or the resolver
    /// was replaced) is taken away: the next one is told, its answer goes to the next one's
    /// resolver only, and the tabs that waited for the old one are not started again.
    #[tokio::test]
    async fn a_question_no_longer_wanted_is_not_answered() {
        let (prompt, events, mut rx) = enabled();
        let (old, next) = (Resolver::default(), Resolver::default());
        assert!(prompt.ask(question("a.test"), old.reply(), &events).is_ok());
        note(&prompt, "a.test");
        let (a, a_tx, mut a_rx) = tab();
        assert!(prompt.note_failed(a, &waiting("a.test"), a_tx.downgrade()));
        old.gone.store(true, Ordering::SeqCst);
        assert!(prompt.ask(question("b.test"), next.reply(), &events).is_ok());
        assert_eq!(asked(&mut rx), ["a.test", "b.test"]);
        answer_out(&prompt, DnsFallbackAnswer::UntilRecovered, &events);
        assert_eq!(next.answered(), [DnsFallbackAnswer::UntilRecovered]);
        assert!(old.answered().is_empty());
        assert!(!retried(&mut a_rx).await);
    }

    /// The answer goes to the question the embedder was told about. When that one went away
    /// after another queued behind it, the answer is dropped and the next one is told; it is
    /// not answered by what the embedder said about the first, also when that answer comes
    /// after the next one was told.
    #[tokio::test]
    async fn an_answer_for_a_question_that_went_away_is_dropped() {
        for answer in [DnsFallbackAnswer::ThisName, DnsFallbackAnswer::UntilRecovered] {
            for told_next in [false, true] {
                let (prompt, events, mut rx) = enabled();
                let (old, next) = (Resolver::default(), Resolver::default());
                assert!(prompt.ask(question("a.test"), old.reply(), &events).is_ok());
                let first = prompt.question(&events).unwrap();
                assert!(prompt.ask(question("b.test"), next.reply(), &events).is_ok());
                assert_eq!(asked(&mut rx), ["a.test"]);
                old.gone.store(true, Ordering::SeqCst);
                if told_next {
                    assert_eq!(prompt.question(&events).unwrap().host, "b.test");
                }
                prompt.answer(first.token, answer, &events);
                assert!(next.answered().is_empty(), "{answer:?} {told_next}");
                assert_eq!(asked(&mut rx), ["b.test"], "{answer:?} {told_next}");
                let second = prompt.question(&events).unwrap();
                assert_ne!(second.token, first.token);
                prompt.answer(second.token, answer, &events);
                assert_eq!(next.answered(), [answer]);
            }
        }
    }

    /// A question that stops being wanted while the answer to it comes in: the answer goes
    /// nowhere, the next one is told, and no question is left out.
    #[tokio::test]
    async fn an_answer_with_nothing_left_out_does_nothing() {
        let (prompt, events, mut rx) = enabled();
        let only = Resolver::default();
        assert!(prompt.ask(question("a.test"), only.reply(), &events).is_ok());
        let told = prompt.question(&events).unwrap();
        only.gone.store(true, Ordering::SeqCst);
        prompt.answer(told.token, DnsFallbackAnswer::UntilRecovered, &events);
        assert!(only.answered().is_empty());
        assert_eq!(asked(&mut rx), ["a.test"]);
        assert!(prompt.question(&events).is_none());
    }

    /// An answer goes to the questions out that ask the same, and not to one for another
    /// server or for another reason: that one is told next.
    #[tokio::test]
    async fn an_answer_goes_only_to_questions_that_ask_the_same() {
        let (prompt, events, mut rx) = enabled();
        let (first, same, other_server, rejected) = (
            Resolver::default(),
            Resolver::default(),
            Resolver::default(),
            Resolver::default(),
        );
        assert!(prompt.ask(question("a.test"), first.reply(), &events).is_ok());
        assert!(prompt.ask(question("b.test"), same.reply(), &events).is_ok());
        let mut elsewhere = question("c.test");
        elsewhere.server = "other.test".to_string();
        assert!(prompt.ask(elsewhere, other_server.reply(), &events).is_ok());
        let mut warning = question("d.test");
        warning.reason = DnsFallbackReason::CertificateRejected;
        assert!(prompt.ask(warning, rejected.reply(), &events).is_ok());
        assert_eq!(asked(&mut rx), ["a.test"]);
        answer_out(&prompt, DnsFallbackAnswer::UntilRecovered, &events);
        assert_eq!(first.answered(), [DnsFallbackAnswer::UntilRecovered]);
        assert_eq!(same.answered(), [DnsFallbackAnswer::UntilRecovered]);
        assert!(other_server.answered().is_empty());
        assert!(rejected.answered().is_empty());
        assert_eq!(asked(&mut rx), ["c.test"]);
    }

    /// A question out does not keep the prompt, or the event bus, alive once the engine let go
    /// of them.
    #[tokio::test]
    async fn a_question_out_does_not_keep_the_prompt() {
        let (events, mut rx) = broadcast::channel(8);
        let prompt = Arc::new(DnsFallbackPrompt::default());
        prompt.set_enabled(true);
        let asker = prompt.asker(events.clone());
        // Stands in for a resolver's question, which holds its asker.
        struct Holding {
            _asker: Arc<dyn AskFallback>,
        }
        impl Reply for Holding {
            fn wanted(&self) -> bool {
                true
            }
            fn answer(self: Box<Self>, _: DnsFallbackAnswer) {}
        }
        let holding = Box::new(Holding { _asker: asker });
        assert!(prompt.ask(question("a.test"), holding, &events).is_ok());
        let weak = Arc::downgrade(&prompt);
        drop(prompt);
        drop(events);
        assert!(weak.upgrade().is_none());
        let _ = rx.try_recv();
        assert!(matches!(rx.try_recv(), Err(broadcast::error::TryRecvError::Closed)));
    }

    /// The question stops being wanted while its answer is taken in (the network process went
    /// away): no panic, and nothing is left out.
    #[tokio::test]
    async fn a_question_that_goes_away_during_the_answer_does_not_panic() {
        struct Flipping(Arc<std::sync::atomic::AtomicUsize>);
        impl Reply for Flipping {
            fn wanted(&self) -> bool {
                self.0.fetch_add(1, Ordering::SeqCst) < 2
            }
            fn answer(self: Box<Self>, _: DnsFallbackAnswer) {}
        }
        let (prompt, events, _rx) = enabled();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        assert!(prompt
            .ask(question("a.test"), Box::new(Flipping(Arc::clone(&calls))), &events)
            .is_ok());
        let told = prompt.question(&events).unwrap();
        prompt.answer(told.token, DnsFallbackAnswer::UntilRecovered, &events);
        assert!(prompt.question(&events).is_none());
    }

    /// An embedder that answers from the event handler is in before the lookup that asked
    /// noted its name: the tab whose navigation fails on it after that is still started again.
    #[tokio::test]
    async fn an_answer_before_the_pending_note_still_starts_the_tab_again() {
        for answer in [DnsFallbackAnswer::UntilRecovered, DnsFallbackAnswer::ThisName] {
            let (prompt, events, _rx) = enabled();
            ask(&prompt, "a.test", &events);
            answer_out(&prompt, answer, &events);
            note(&prompt, "a.test");
            let (a, a_tx, mut a_rx) = tab();
            assert!(
                prompt.note_failed(a, &waiting("a.test"), a_tx.downgrade()),
                "{answer:?}"
            );
            assert!(retried(&mut a_rx).await, "{answer:?}");
        }
    }

    /// A lookup that failed waiting while the question was out, and noted its name only after
    /// the allow for every name took the last question away: its tab is started again too,
    /// once. A new question ends that.
    #[tokio::test]
    async fn a_name_noted_after_an_allow_for_every_name_starts_again() {
        let (prompt, events, _rx) = enabled();
        ask(&prompt, "a.test", &events);
        answer_out(&prompt, DnsFallbackAnswer::UntilRecovered, &events);
        note(&prompt, "b.test");
        let (b, b_tx, mut b_rx) = tab();
        assert!(prompt.note_failed(b, &waiting("b.test"), b_tx.downgrade()));
        assert!(retried(&mut b_rx).await);
        assert!(!prompt.note_failed(b, &waiting("b.test"), b_tx.downgrade()));

        ask(&prompt, "x.test", &events);
        answer_out(&prompt, DnsFallbackAnswer::ThisName, &events);
        let (c, c_tx, mut c_rx) = tab();
        assert!(!prompt.note_failed(c, &waiting("c.test"), c_tx.downgrade()));
        assert!(!retried(&mut c_rx).await);
    }

    /// With as many allowed names as are kept, the name of the next answer still counts.
    #[tokio::test]
    async fn a_name_allowed_when_the_allowed_names_are_full_is_kept() {
        let (prompt, events, _rx) = enabled();
        ask(&prompt, "a.test", &events);
        answer_out(&prompt, DnsFallbackAnswer::UntilRecovered, &events);
        // a.test is one of them.
        for n in 1..MOST_PENDING {
            let (tab_id, tx, _rx) = tab();
            assert!(prompt.note_failed(tab_id, &waiting(&format!("n{n}.test")), tx.downgrade()));
        }
        assert_eq!(prompt.state.lock().allowed.len(), MOST_PENDING);
        ask(&prompt, "b.test", &events);
        answer_out(&prompt, DnsFallbackAnswer::ThisName, &events);
        let (b, b_tx, mut b_rx) = tab();
        assert!(prompt.note_failed(b, &waiting("b.test"), b_tx.downgrade()));
        assert!(retried(&mut b_rx).await);
    }

    /// A navigation that fails while the answer is on its way to the resolver waits for it to
    /// be taken, and is started again after, not before: started before, it would fail again.
    /// Also when the name was allowed in an earlier outage.
    #[tokio::test]
    async fn a_failure_while_the_answer_is_taken_waits_for_it() {
        struct Taking {
            prompt: std::sync::Weak<DnsFallbackPrompt>,
            tab: (TabId, FailedTab),
            queued: Arc<AtomicBool>,
        }
        impl Reply for Taking {
            fn wanted(&self) -> bool {
                true
            }
            fn answer(self: Box<Self>, _: DnsFallbackAnswer) {
                let prompt = self.prompt.upgrade().unwrap();
                note(&prompt, "a.test");
                assert!(prompt.note_failed(self.tab.0, &waiting("a.test"), self.tab.1.clone()));
                let queued = prompt.state.lock().failed.contains_key(&self.tab.0);
                self.queued.store(queued, Ordering::SeqCst);
            }
        }
        for allowed_before in [false, true] {
            let (prompt, events, _rx) = enabled();
            let prompt = Arc::new(prompt);
            if allowed_before {
                ask(&prompt, "a.test", &events);
                answer_out(&prompt, DnsFallbackAnswer::ThisName, &events);
            }
            let (a, a_tx, mut a_rx) = tab();
            let queued = Arc::new(AtomicBool::new(false));
            let reply = Box::new(Taking {
                prompt: Arc::downgrade(&prompt),
                tab: (a, a_tx.downgrade()),
                queued: Arc::clone(&queued),
            });
            assert!(prompt.ask(question("a.test"), reply, &events).is_ok());
            answer_out(&prompt, DnsFallbackAnswer::UntilRecovered, &events);
            assert!(
                queued.load(Ordering::SeqCst),
                "allowed before {allowed_before}: started before the resolver had the answer"
            );
            assert!(retried(&mut a_rx).await, "allowed before {allowed_before}");
        }
    }

    /// A tab started again at once after one allow is started again at once after the next one
    /// too, each time once.
    #[tokio::test]
    async fn a_late_failure_starts_again_once_after_every_allow() {
        // The question the second allow answers: about the name itself, or another one.
        for (host, answer) in [
            ("a.test", DnsFallbackAnswer::ThisName),
            ("a.test", DnsFallbackAnswer::UntilRecovered),
            ("b.test", DnsFallbackAnswer::UntilRecovered),
        ] {
            let (prompt, events, _rx) = enabled();
            let (a, a_tx, mut a_rx) = tab();
            for (host, answer) in [("a.test", DnsFallbackAnswer::ThisName), (host, answer)] {
                ask(&prompt, host, &events);
                answer_out(&prompt, answer, &events);
                assert!(
                    prompt.note_failed(a, &waiting("a.test"), a_tx.downgrade()),
                    "{host} {answer:?}"
                );
                assert!(retried(&mut a_rx).await, "{host} {answer:?}");
                assert!(!prompt.note_failed(a, &waiting("a.test"), a_tx.downgrade()));
                assert!(!retried(&mut a_rx).await);
            }
        }
    }

    /// A no to one server's question leaves the navigations that may wait for another's: that
    /// one's allow starts them again.
    #[tokio::test]
    async fn a_no_for_one_server_keeps_what_waits_for_another() {
        let (prompt, events, _rx) = enabled();
        ask(&prompt, "a.test", &events);
        ask_for(&prompt, "c.test", "other.test", &events);
        note_for(&prompt, "c.test", "other.test");
        let (c, c_tx, mut c_rx) = tab();
        assert!(prompt.note_failed(c, &waiting("c.test"), c_tx.downgrade()));
        answer_out(&prompt, DnsFallbackAnswer::Deny, &events);
        assert!(!retried(&mut c_rx).await);
        answer_out(&prompt, DnsFallbackAnswer::UntilRecovered, &events);
        assert!(retried(&mut c_rx).await);
    }

    /// A navigation whose failure comes in after the allow (its error was on the way to the
    /// tab) is started again at once, every tab that failed on that name, each once. A name
    /// the allow did not cover is not.
    #[tokio::test]
    async fn a_failure_that_comes_in_after_the_allow_starts_again_at_once() {
        let (prompt, events, _rx) = enabled();
        ask(&prompt, "a.test", &events);
        note(&prompt, "a.test");
        note(&prompt, "b.test");
        answer_out(&prompt, DnsFallbackAnswer::ThisName, &events);
        // The resolver asks about the next name that waited.
        ask(&prompt, "b.test", &events);
        let (a, a_tx, mut a_rx) = tab();
        let (again, again_tx, mut again_rx) = tab();
        let (b, b_tx, mut b_rx) = tab();
        assert!(prompt.note_failed(a, &waiting("a.test"), a_tx.downgrade()));
        assert!(prompt.note_failed(again, &waiting("a.test"), again_tx.downgrade()));
        assert!(prompt.note_failed(b, &waiting("b.test"), b_tx.downgrade()));
        assert!(retried(&mut a_rx).await);
        assert!(retried(&mut again_rx).await);
        // b.test still waits for its own question.
        assert!(!retried(&mut b_rx).await);
        // Started again, it failed waiting once more: not again.
        assert!(!prompt.note_failed(a, &waiting("a.test"), a_tx.downgrade()));
        assert!(!retried(&mut a_rx).await);
    }

    /// Names are taken only while a question is out, and only so many.
    #[tokio::test]
    async fn pending_names_are_bounded() {
        let (prompt, events, _rx) = enabled();
        note(&prompt, "early.test");
        assert!(prompt.state.lock().pending.is_empty());
        ask(&prompt, "a.test", &events);
        for n in 0..MOST_PENDING + 10 {
            note(&prompt, &format!("n{n}.test"));
        }
        assert_eq!(prompt.state.lock().pending.len(), MOST_PENDING);
    }

    /// A lookup of an allowed name notes itself only after the next question went out: its
    /// navigation is started again at once, and no later answer is needed for it. Started again
    /// it may wait like any other, once more in a new outage.
    #[tokio::test]
    async fn a_name_noted_after_its_allow_does_not_wait_for_the_next_question() {
        for next in [DnsFallbackAnswer::Deny, DnsFallbackAnswer::ThisName] {
            let (prompt, events, _rx) = enabled();
            ask(&prompt, "a.test", &events);
            answer_out(&prompt, DnsFallbackAnswer::ThisName, &events);
            ask(&prompt, "b.test", &events);
            note(&prompt, "a.test");
            let (a, a_tx, mut a_rx) = tab();
            assert!(prompt.note_failed(a, &waiting("a.test"), a_tx.downgrade()));
            assert!(retried(&mut a_rx).await, "{next:?}: a.test was not started again");
            answer_out(&prompt, next, &events);
            assert!(!retried(&mut a_rx).await, "{next:?}: a.test was started twice");

            // The next outage asks about it again: it waits for that answer, also in a tab that
            // was not started again before.
            ask(&prompt, "a.test", &events);
            note(&prompt, "a.test");
            let (other, other_tx, mut other_rx) = tab();
            assert!(prompt.note_failed(a, &waiting("a.test"), a_tx.downgrade()));
            assert!(prompt.note_failed(other, &waiting("a.test"), other_tx.downgrade()));
            for rx in [&mut a_rx, &mut other_rx] {
                assert!(!retried(rx).await, "{next:?}: started before the answer");
            }
            answer_out(&prompt, DnsFallbackAnswer::ThisName, &events);
            for rx in [&mut a_rx, &mut other_rx] {
                assert!(retried(rx).await, "{next:?}: not started after the answer");
            }
        }
    }

    /// A navigation follows the answer to the question of the resolver that failed its lookup,
    /// whatever the answer to another resolver's, before it or after it.
    #[tokio::test]
    async fn a_navigation_follows_the_answer_to_its_own_question() {
        use DnsFallbackAnswer::{Deny, ThisName, UntilRecovered};
        for allow in [ThisName, UntilRecovered] {
            for own_first in [true, false] {
                for own_allowed in [true, false] {
                    let what = format!("{allow:?}, own first {own_first}, own allowed {own_allowed}");
                    let (prompt, events, _rx) = enabled();
                    let (own, other) = (("new.test", "new-dns.test"), ("old.test", "old-dns.test"));
                    for (host, server) in if own_first { [own, other] } else { [other, own] } {
                        ask_for(&prompt, host, server, &events);
                    }
                    note_for(&prompt, own.0, own.1);
                    let (a, a_tx, mut a_rx) = tab();
                    assert!(prompt.note_failed(a, &waiting(own.0), a_tx.downgrade()), "{what}");
                    for _ in 0..2 {
                        let host = prompt.question(&events).unwrap().host;
                        let allowed = (host == own.0) == own_allowed;
                        answer_out(&prompt, if allowed { allow } else { Deny }, &events);
                        assert_eq!(retried(&mut a_rx).await, own_allowed && host == own.0, "{what}: {host}");
                    }
                    assert_eq!(prompt.waiting_tabs(), 0, "{what}");
                    assert!(prompt.state.lock().pending.is_empty(), "{what}");
                }
            }
        }
    }

    /// Two resolvers ask about the same name: each tab follows the answer to the question its
    /// own lookup waits for.
    #[tokio::test]
    async fn two_questions_on_one_name_are_told_apart() {
        for old_allowed in [true, false] {
            let (prompt, events, _rx) = enabled();
            let (old, old_tx, mut old_rx) = tab();
            let (new, new_tx, mut new_rx) = tab();
            for (tab_id, tx, server) in [(old, &old_tx, "old-dns.test"), (new, &new_tx, "new-dns.test")] {
                ask_for(&prompt, "a.test", server, &events);
                note_for(&prompt, "a.test", server);
                assert!(prompt.note_failed(tab_id, &waiting("a.test"), tx.downgrade()));
            }
            let answers = [DnsFallbackAnswer::ThisName, DnsFallbackAnswer::Deny];
            let [first, second] = if old_allowed { answers } else { [answers[1], answers[0]] };
            answer_out(&prompt, first, &events);
            assert_eq!(retried(&mut old_rx).await, old_allowed);
            assert!(!retried(&mut new_rx).await, "started by the other question's answer");
            answer_out(&prompt, second, &events);
            assert!(!retried(&mut old_rx).await, "started by the other question's answer");
            assert_eq!(retried(&mut new_rx).await, !old_allowed);
        }
    }

    /// A failure that comes in after the allow of its own question is started again at once,
    /// also when another resolver asks by then and a lookup of the same name waits for that
    /// question. A navigation of that lookup is started once too, and then follows its own
    /// answer.
    #[tokio::test]
    async fn a_late_failure_is_not_held_by_another_question() {
        use DnsFallbackAnswer::{Deny, ThisName, UntilRecovered};
        for (allow, next) in [(ThisName, Deny), (UntilRecovered, Deny), (ThisName, UntilRecovered)] {
            // The other question is about the same name, or another one.
            for asked in ["a.test", "b.test"] {
                for (noted, other_noted) in [(true, true), (true, false), (false, true)] {
                    let what = format!("{allow:?} {next:?} {asked}, noted {noted}, other noted {other_noted}");
                    let (prompt, events, _rx) = enabled();
                    ask_for(&prompt, "a.test", "old-dns.test", &events);
                    ask_for(&prompt, asked, "new-dns.test", &events);
                    if noted {
                        note_for(&prompt, "a.test", "old-dns.test");
                    }
                    answer_out(&prompt, allow, &events);
                    if other_noted {
                        note_for(&prompt, "a.test", "new-dns.test");
                    }
                    let (old, old_tx, mut old_rx) = tab();
                    assert!(
                        prompt.note_failed(old, &waiting("a.test"), old_tx.downgrade()),
                        "{what}"
                    );
                    assert!(retried(&mut old_rx).await, "{what}");

                    let (new, new_tx, mut new_rx) = tab();
                    for started in [true, false] {
                        note_for(&prompt, "a.test", "new-dns.test");
                        assert!(
                            prompt.note_failed(new, &waiting("a.test"), new_tx.downgrade()),
                            "{what}"
                        );
                        assert_eq!(retried(&mut new_rx).await, started, "{what}");
                    }
                    assert_eq!(prompt.waiting_tabs(), 1, "{what}");
                    answer_out(&prompt, next, &events);
                    assert_eq!(retried(&mut new_rx).await, next != Deny, "{what}");
                    assert!(!retried(&mut old_rx).await, "{what}");
                    assert_eq!(prompt.waiting_tabs(), 0, "{what}");
                }
            }
        }
    }

    /// The same for a name nobody was asked about, after an allow for every name.
    #[tokio::test]
    async fn an_allow_for_every_name_holds_with_another_question_noted() {
        let (prompt, events, _rx) = enabled();
        ask_for(&prompt, "a.test", "old-dns.test", &events);
        ask_for(&prompt, "b.test", "new-dns.test", &events);
        answer_out(&prompt, DnsFallbackAnswer::UntilRecovered, &events);
        note_for(&prompt, "c.test", "new-dns.test");
        let (c, c_tx, mut c_rx) = tab();
        assert!(prompt.note_failed(c, &waiting("c.test"), c_tx.downgrade()));
        assert!(retried(&mut c_rx).await);
    }

    /// A question taken back lets go of the navigations that wait for it and no others: an
    /// allow of the question left starts only its own again.
    #[tokio::test]
    async fn a_question_taken_back_leaves_what_waits_for_another() {
        for own_gone in [true, false] {
            let (prompt, events, _rx) = enabled();
            let own = ask_for(&prompt, "a.test", "new-dns.test", &events);
            let other = ask_for(&prompt, "a.test", "old-dns.test", &events);
            note_for(&prompt, "a.test", "new-dns.test");
            let (a, a_tx, mut a_rx) = tab();
            assert!(prompt.note_failed(a, &waiting("a.test"), a_tx.downgrade()));
            let gone = if own_gone { own } else { other };
            gone.gone.store(true, Ordering::SeqCst);
            answer_out(&prompt, DnsFallbackAnswer::UntilRecovered, &events);
            assert_eq!(retried(&mut a_rx).await, !own_gone, "own gone {own_gone}");
            assert_eq!(prompt.waiting_tabs(), 0);
        }
    }

    /// A name that waits for the other reason of its server than the question out is about: the
    /// resolver asks about it next, and that answer counts. With the question taken back
    /// instead, nothing waits any more.
    #[tokio::test]
    async fn a_name_waits_for_the_question_with_its_own_reason() {
        for taken_back in [false, true] {
            let (prompt, events, _rx) = enabled();
            let first = ask_for(&prompt, "a.test", "dns.test", &events);
            prompt.note_pending("b.test", "dns.test", DnsFallbackReason::CertificateRejected);
            let (b, b_tx, mut b_rx) = tab();
            assert!(prompt.note_failed(b, &waiting("b.test"), b_tx.downgrade()));
            if taken_back {
                first.gone.store(true, Ordering::SeqCst);
                assert!(prompt.question(&events).is_none());
                assert_eq!(prompt.waiting_tabs(), 0);
                assert!(prompt.state.lock().pending.is_empty());
                continue;
            }
            answer_out(&prompt, DnsFallbackAnswer::Deny, &events);
            let mut next = question("b.test");
            next.reason = DnsFallbackReason::CertificateRejected;
            assert!(prompt.ask(next, Resolver::default().reply(), &events).is_ok());
            assert!(!retried(&mut b_rx).await);
            answer_out(&prompt, DnsFallbackAnswer::ThisName, &events);
            assert!(retried(&mut b_rx).await);
        }
    }
}
