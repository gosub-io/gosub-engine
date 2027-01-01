//! Per-tab session history.
//!
//! The history is a **tree**, not a linear stack: navigating away from an entry that already
//! has forward entries does not discard them - the new page becomes another child of the
//! current entry, so the old path survives as a sibling branch. Back walks to the parent;
//! forward walks to a child (the most recently visited one by default, or one the embedder
//! picks when there are several). A linear back/forward UI is a strict subset: it simply
//! always takes the default forward child.
//!
//! Like [`ScrollState`](super::scroll::ScrollState) this is deliberately pure - no engine
//! dependencies - so it is unit-tested in isolation. The [`TabWorker`](super::worker) owns one
//! per tab, records committed navigations into it, and drives back/forward from it.
//!
//! Entries live in an append-only arena; ids are stable indices and entries are never
//! removed, so an id handed to the embedder stays valid for the tab's lifetime.
//!
//! A [`History`] serializes (for session restore) and comes back through
//! [`TabCommand::RestoreHistory`](crate::events::TabCommand::RestoreHistory). Reading one back
//! checks the tree, so a damaged file is an error rather than a panic later.

use serde::{Deserialize, Serialize};
use url::Url;

/// Stable identifier of a history entry within one tab. Only meaningful for the tab that
/// issued it.
#[derive(Debug, Copy, Clone, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct HistoryEntryId(pub usize);

/// One entry in a tab's history tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntry {
    pub url: Url,
    /// Document title, updated as the page's title becomes known.
    pub title: Option<String>,
    /// Scroll offset (CSS px) when the user last left this entry; restored on return.
    pub scroll: (i32, i32),
    /// Whether back/forward may re-navigate here. A POST answer restored from a session is
    /// not: its body was not kept, so it could only be fetched wrongly (see
    /// [`History::restored`]).
    pub navigable: bool,
    /// The page is the answer to a POST. Its body is not kept, so after a restore the entry
    /// can no longer be reached (see [`History::restored`]).
    pub post: bool,
    /// The loaded document that holds this entry, as the tab numbers them: the entries a
    /// document made of itself (a fragment, `history.pushState`) share its number, and moving
    /// between them does not load it again. `None` for an entry no document holds yet. Not
    /// saved with the history.
    pub document: Option<u64>,
    /// The key the document's scripts keep this entry's state under (`history.pushState`),
    /// given back to them when the page returns here. Not saved with the history.
    pub state: Option<u64>,
    parent: Option<HistoryEntryId>,
    children: Vec<HistoryEntryId>,
    /// Which child to follow on a plain "forward": the most recently visited one.
    preferred_child: Option<HistoryEntryId>,
}

/// Embedder-facing snapshot of the tree, sent with every change so shells never have to
/// query. `forward` lists the current entry's navigable children, preferred first.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct HistorySnapshot {
    pub current: Option<HistoryEntryId>,
    pub can_go_back: bool,
    pub forward: Vec<HistoryEntrySummary>,
    /// Every entry, in creation order (index == `HistoryEntryId.0`); lets a shell render a
    /// full history view without further round-trips.
    pub entries: Vec<HistoryEntrySummary>,
}

/// The public part of a [`HistoryEntry`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryEntrySummary {
    pub id: HistoryEntryId,
    pub url: Url,
    pub title: Option<String>,
    pub parent: Option<HistoryEntryId>,
}

/// Tree-structured session history for one tab.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(into = "HistoryData", try_from = "HistoryData")]
pub struct History {
    entries: Vec<HistoryEntry>,
    current: Option<HistoryEntryId>,
}

impl History {
    /// Record a committed navigation to a new page: append a child of the current entry and
    /// move to it. When the current entry already has children this forks a new branch.
    pub fn push(&mut self, url: Url, title: Option<String>) -> HistoryEntryId {
        let id = HistoryEntryId(self.entries.len());
        self.entries.push(HistoryEntry {
            url,
            title,
            scroll: (0, 0),
            navigable: true,
            post: false,
            document: None,
            state: None,
            parent: self.current,
            children: Vec::new(),
            preferred_child: None,
        });
        if let Some(cur) = self.current {
            let parent = &mut self.entries[cur.0];
            parent.children.push(id);
            parent.preferred_child = Some(id);
        }
        self.current = Some(id);
        id
    }

    /// A new entry of `document` after the current one, when the document holds as many as it
    /// may: the entries of `document` up to the current one each take the next one's place and
    /// the oldest goes, so the current entry is free for `url`. The tree does not grow, and
    /// back still leads through the entries in the order they were made. Returns the current
    /// entry.
    pub fn shift_in(&mut self, document: u64, url: Url, title: Option<String>) -> Option<HistoryEntryId> {
        let current = self.current?;
        let mut path = vec![current];
        while let Some(parent) = self.entries[path[path.len() - 1].0].parent {
            if self.entries[parent.0].document != Some(document) {
                break;
            }
            path.push(parent);
        }
        path.reverse();
        for pair in path.windows(2) {
            let next = self.entries[pair[1].0].clone();
            let entry = &mut self.entries[pair[0].0];
            entry.url = next.url;
            entry.title = next.title;
            entry.scroll = next.scroll;
            entry.state = next.state;
        }
        let entry = &mut self.entries[current.0];
        entry.url = url;
        entry.title = title;
        entry.scroll = (0, 0);
        entry.state = None;
        Some(current)
    }

    /// Record whether `id`'s document was the answer to a POST.
    pub fn set_post(&mut self, id: HistoryEntryId, post: bool) {
        if let Some(entry) = self.entries.get_mut(id.0) {
            entry.post = post;
        }
    }

    /// Record which document holds `id`, and the key of its state.
    pub fn set_document(&mut self, id: HistoryEntryId, document: Option<u64>, state: Option<u64>) {
        if let Some(entry) = self.entries.get_mut(id.0) {
            entry.document = document;
            entry.state = state;
        }
    }

    /// Replace the current entry's URL in place (server redirects, fragment changes that
    /// should not create an entry). No-op without a current entry.
    pub fn replace_current_url(&mut self, url: Url) {
        if let Some(cur) = self.current {
            self.entries[cur.0].url = url;
        }
    }

    pub fn current(&self) -> Option<HistoryEntryId> {
        self.current
    }

    pub fn current_entry(&self) -> Option<&HistoryEntry> {
        self.current.map(|id| &self.entries[id.0])
    }

    pub fn entry(&self, id: HistoryEntryId) -> Option<&HistoryEntry> {
        self.entries.get(id.0)
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// How many entries `document` holds (see [`HistoryEntry::document`]), on every branch.
    pub fn entries_of(&self, document: u64) -> usize {
        self.entries.iter().filter(|e| e.document == Some(document)).count()
    }

    /// A new entry of `document` for `url` after the current one, where the document may hold
    /// `cap` entries. Past that no entry is made: the current entry's forward one of the same
    /// document takes `url`, and what came after it is cut off, or without one the oldest goes
    /// ([`Self::shift_in`]). So the tree stays bounded however often the page goes back and
    /// pushes.
    pub fn push_within(
        &mut self,
        document: u64,
        cap: usize,
        url: Url,
        title: Option<String>,
    ) -> Option<HistoryEntryId> {
        if self.entries_of(document) < cap {
            return Some(self.push(url, title));
        }
        let current = self.current?;
        let forward = self.entries[current.0]
            .preferred_child
            .filter(|next| self.entries[next.0].document == Some(document));
        let Some(next) = forward else {
            return self.shift_in(document, url, title);
        };
        let entry = &mut self.entries[next.0];
        entry.url = url;
        entry.title = title;
        entry.scroll = (0, 0);
        entry.state = None;
        entry.post = false;
        entry.children.clear();
        entry.preferred_child = None;
        self.current = Some(next);
        Some(next)
    }

    /// Update the current entry's title (once the document's `<title>` is known).
    pub fn set_current_title(&mut self, title: Option<String>) {
        if let Some(cur) = self.current {
            self.entries[cur.0].title = title;
        }
    }

    /// Update one entry's title, wherever the cursor is.
    pub fn set_entry_title(&mut self, id: HistoryEntryId, title: Option<String>) {
        if let Some(entry) = self.entries.get_mut(id.0) {
            entry.title = title;
        }
    }

    /// Remember the scroll offset of the current entry (call before leaving it).
    pub fn set_current_scroll(&mut self, x: i32, y: i32) {
        if let Some(cur) = self.current {
            self.entries[cur.0].scroll = (x, y);
        }
    }

    /// Set the scroll offset kept for `id`.
    pub fn set_entry_scroll(&mut self, id: HistoryEntryId, x: i32, y: i32) {
        if let Some(entry) = self.entries.get_mut(id.0) {
            entry.scroll = (x, y);
        }
    }

    /// Nearest navigable ancestor of the current entry.
    fn back_target(&self) -> Option<HistoryEntryId> {
        let mut node = self.entries[self.current?.0].parent;
        while let Some(id) = node {
            if self.entries[id.0].navigable {
                return Some(id);
            }
            node = self.entries[id.0].parent;
        }
        None
    }

    /// The nearest navigable entries after the current one, preferred branch first. Forward
    /// passes an entry that cannot be navigated to, as back does.
    pub fn forward_targets(&self) -> Vec<HistoryEntryId> {
        let mut out = Vec::new();
        // Depth first, without recursion: a restored tree may be as deep as its file is long.
        let mut stack: Vec<HistoryEntryId> = self.current.map(|cur| self.forward_children(cur)).unwrap_or_default();
        while let Some(id) = stack.pop() {
            if self.entries[id.0].navigable {
                out.push(id);
            } else {
                stack.extend(self.forward_children(id));
            }
        }
        out
    }

    /// `id`'s children, preferred one first, reversed for popping off a stack.
    fn forward_children(&self, id: HistoryEntryId) -> Vec<HistoryEntryId> {
        let entry = &self.entries[id.0];
        let mut children = entry.children.clone();
        if let Some(pos) = entry
            .preferred_child
            .and_then(|p| children.iter().position(|c| *c == p))
        {
            children.swap(0, pos);
        }
        children.reverse();
        children
    }

    pub fn can_go_back(&self) -> bool {
        self.back_target().is_some()
    }

    pub fn can_go_forward(&self) -> bool {
        !self.forward_targets().is_empty()
    }

    /// Move to the nearest navigable ancestor. Returns the entry moved to.
    pub fn go_back(&mut self) -> Option<HistoryEntryId> {
        let id = self.back_target()?;
        self.current = Some(id);
        Some(id)
    }

    /// Move to `entry` if it is a navigable forward child of the current entry, or to the
    /// preferred forward child when `entry` is `None`. Choosing a branch makes it the
    /// preferred one, so a later plain forward retraces the user's last choice. Returns the
    /// entry moved to.
    pub fn go_forward(&mut self, entry: Option<HistoryEntryId>) -> Option<HistoryEntryId> {
        let targets = self.forward_targets();
        let id = match entry {
            Some(id) if targets.contains(&id) => id,
            Some(_) => return None,
            None => *targets.first()?,
        };
        // The path down to it becomes the preferred one, through any entry it passed.
        let mut node = id;
        while let Some(parent) = self.entries[node.0].parent {
            self.entries[parent.0].preferred_child = Some(node);
            if Some(parent) == self.current {
                break;
            }
            node = parent;
        }
        self.current = Some(id);
        Some(id)
    }

    /// Jump to any navigable entry in the tree (a full history view picking an entry).
    /// Marks the path to it from the root as preferred so a later "forward" retraces it, also
    /// past an entry back skips.
    pub fn go_to(&mut self, id: HistoryEntryId) -> Option<HistoryEntryId> {
        let entry = self.entries.get(id.0)?;
        if !entry.navigable {
            return None;
        }
        let mut node = id;
        while let Some(parent) = self.entries[node.0].parent {
            self.entries[parent.0].preferred_child = Some(node);
            node = parent;
        }
        self.current = Some(id);
        Some(id)
    }

    /// This history as a tab restored from it holds it: the POST answers, whose bodies are
    /// gone, can no longer be reached, and no entry is held by a document of the tab yet. Also
    /// returns the entry the tab should show: the current one, or for a POST answer its nearest
    /// reachable ancestor; `None` when there is none.
    pub fn restored(mut self) -> (History, Option<HistoryEntryId>) {
        for entry in &mut self.entries {
            // numbered by the tab the history comes from
            entry.document = None;
            entry.state = None;
            if entry.post {
                entry.navigable = false;
            }
        }
        let mut node = self.current;
        while let Some(id) = node {
            if self.entries[id.0].navigable {
                break;
            }
            node = self.entries[id.0].parent;
        }
        self.current = node;
        (self, node)
    }

    pub fn snapshot(&self) -> HistorySnapshot {
        let summary = |id: HistoryEntryId| {
            let e = &self.entries[id.0];
            HistoryEntrySummary {
                id,
                url: e.url.clone(),
                title: e.title.clone(),
                parent: e.parent,
            }
        };
        HistorySnapshot {
            current: self.current,
            can_go_back: self.can_go_back(),
            forward: self.forward_targets().into_iter().map(summary).collect(),
            entries: (0..self.entries.len()).map(|i| summary(HistoryEntryId(i))).collect(),
        }
    }
}

/// [`History`] as it is written out. Children are not stored: they follow from each entry's
/// parent, in the order the entries were made.
#[derive(Serialize, Deserialize)]
struct HistoryData {
    entries: Vec<EntryData>,
    current: Option<usize>,
}

#[derive(Serialize, Deserialize)]
struct EntryData {
    url: String,
    title: Option<String>,
    scroll: (i32, i32),
    navigable: bool,
    post: bool,
    parent: Option<usize>,
    preferred_child: Option<usize>,
}

impl From<History> for HistoryData {
    fn from(history: History) -> Self {
        HistoryData {
            entries: history
                .entries
                .into_iter()
                .map(|e| EntryData {
                    url: e.url.into(),
                    title: e.title,
                    scroll: e.scroll,
                    navigable: e.navigable,
                    post: e.post,
                    parent: e.parent.map(|p| p.0),
                    preferred_child: e.preferred_child.map(|c| c.0),
                })
                .collect(),
            current: history.current.map(|c| c.0),
        }
    }
}

impl TryFrom<HistoryData> for History {
    type Error = String;

    /// A parent comes before its children (the arena only grows), so `parent < index` also
    /// rules out cycles.
    fn try_from(data: HistoryData) -> Result<Self, String> {
        let mut entries: Vec<HistoryEntry> = Vec::with_capacity(data.entries.len());
        for (index, e) in data.entries.into_iter().enumerate() {
            let url = Url::parse(&e.url).map_err(|err| format!("entry {index}: {err}"))?;
            if let Some(parent) = e.parent {
                if parent >= index {
                    return Err(format!("entry {index}: parent {parent} is not before it"));
                }
                entries[parent].children.push(HistoryEntryId(index));
            }
            entries.push(HistoryEntry {
                url,
                title: e.title,
                scroll: e.scroll,
                navigable: e.navigable,
                post: e.post,
                document: None,
                state: None,
                parent: e.parent.map(HistoryEntryId),
                children: Vec::new(),
                preferred_child: e.preferred_child.map(HistoryEntryId),
            });
        }
        for (index, entry) in entries.iter().enumerate() {
            if let Some(child) = entry.preferred_child {
                if !entry.children.contains(&child) {
                    return Err(format!("entry {index}: preferred child {} is not its child", child.0));
                }
            }
        }
        if let Some(current) = data.current {
            if current >= entries.len() {
                return Err(format!("current entry {current} does not exist"));
            }
        }
        Ok(History {
            entries,
            current: data.current.map(HistoryEntryId),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn u(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    #[test]
    fn empty_history_cannot_move() {
        let mut h = History::default();
        assert!(!h.can_go_back());
        assert!(!h.can_go_forward());
        assert_eq!(h.go_back(), None);
        assert_eq!(h.go_forward(None), None);
        assert_eq!(h.current(), None);
    }

    #[test]
    fn push_then_back_and_forward() {
        let mut h = History::default();
        let a = h.push(u("https://a/"), None);
        let b = h.push(u("https://b/"), None);
        assert_eq!(h.current(), Some(b));
        assert!(h.can_go_back());
        assert!(!h.can_go_forward());

        assert_eq!(h.go_back(), Some(a));
        assert!(!h.can_go_back());
        assert!(h.can_go_forward());
        assert_eq!(h.forward_targets(), vec![b]);

        assert_eq!(h.go_forward(None), Some(b));
        assert!(!h.can_go_forward());
    }

    #[test]
    fn navigating_away_forks_instead_of_discarding() {
        let mut h = History::default();
        let a = h.push(u("https://a/"), None);
        let b = h.push(u("https://b/"), None);
        h.go_back();
        let c = h.push(u("https://c/"), None);

        // Both branches survive; the newest is preferred.
        h.go_back();
        assert_eq!(h.current(), Some(a));
        assert_eq!(h.forward_targets(), vec![c, b]);
        assert_eq!(h.go_forward(None), Some(c));

        // Explicit choice of the older branch.
        h.go_back();
        assert_eq!(h.go_forward(Some(b)), Some(b));
        // Choosing it makes it preferred next time.
        h.go_back();
        assert_eq!(h.forward_targets(), vec![b, c]);
    }

    #[test]
    fn go_forward_rejects_non_children() {
        let mut h = History::default();
        let a = h.push(u("https://a/"), None);
        let _b = h.push(u("https://b/"), None);
        // `a` is the parent, not a forward child.
        assert_eq!(h.go_forward(Some(a)), None);
        assert_eq!(h.go_forward(Some(HistoryEntryId(99))), None);
    }

    #[test]
    fn go_to_jumps_anywhere_and_sets_preference() {
        let mut h = History::default();
        let a = h.push(u("https://a/"), None);
        let b = h.push(u("https://b/"), None);
        let _c = h.push(u("https://c/"), None);
        assert_eq!(h.go_to(a), Some(a));
        assert_eq!(h.current(), Some(a));
        assert_eq!(h.forward_targets(), vec![b]);
        assert_eq!(h.go_to(HistoryEntryId(42)), None);
    }

    #[test]
    fn scroll_and_title_are_per_entry() {
        let mut h = History::default();
        let a = h.push(u("https://a/"), Some("A".into()));
        h.set_current_scroll(0, 500);
        let b = h.push(u("https://b/"), None);
        h.set_current_title(Some("B".into()));
        assert_eq!(h.entry(a).unwrap().scroll, (0, 500));
        assert_eq!(h.entry(b).unwrap().scroll, (0, 0));
        assert_eq!(h.entry(b).unwrap().title.as_deref(), Some("B"));
    }

    #[test]
    fn going_back_and_pushing_at_the_cap_makes_no_entry() {
        let mut h = History::default();
        let first = h.push(u("https://b/"), None);
        h.set_document(first, Some(7), None);
        let mut last = first;
        for i in 1..3 {
            last = h.push_within(7, 3, u(&format!("https://b/#{i}")), None).unwrap();
            h.set_document(last, Some(7), None);
        }
        let tail = h.push(u("https://c/"), None);
        h.go_to(last);
        h.go_back();

        for i in 3..10 {
            let entry = h.push_within(7, 3, u(&format!("https://b/#{i}")), None).unwrap();
            h.set_document(entry, Some(7), None);
            assert_eq!(entry, last);
            h.go_back();
        }
        assert_eq!(h.len(), 4);
        h.go_forward(None);
        assert_eq!(h.current_entry().unwrap().url.as_str(), "https://b/#9");
        assert!(h.forward_targets().is_empty());
        assert!(h.entry(tail).is_some());
    }

    #[test]
    fn shifting_in_drops_the_documents_oldest_entry() {
        let mut h = History::default();
        let other = h.push(u("https://a/"), None);
        let first = h.push(u("https://b/"), None);
        h.set_document(first, Some(7), None);
        let second = h.push(u("https://b/?1"), None);
        h.set_document(second, Some(7), Some(1));
        let third = h.push(u("https://b/?2"), None);
        h.set_document(third, Some(7), Some(2));

        assert_eq!(h.shift_in(7, u("https://b/?3"), None), Some(third));
        assert_eq!(h.len(), 4);
        let urls: Vec<String> = [other, first, second, third]
            .iter()
            .map(|&id| h.entry(id).unwrap().url.to_string())
            .collect();
        assert_eq!(urls, ["https://a/", "https://b/?1", "https://b/?2", "https://b/?3"]);
        assert_eq!(h.entry(first).unwrap().state, Some(1));
        assert_eq!(h.entry(third).unwrap().state, None);
        assert_eq!(h.go_back(), Some(second));
        assert_eq!(h.go_back(), Some(first));
        // the other document's entry stays
        assert_eq!(h.go_back(), Some(other));
    }

    #[test]
    fn non_navigable_entries_are_skipped_by_back() {
        let mut h = History::default();
        let a = h.push(u("https://a/"), None);
        let post = h.push(u("https://form/"), None);
        h.entries[post.0].navigable = false;
        let _c = h.push(u("https://c/"), None);
        assert_eq!(h.go_back(), Some(a));
    }

    #[test]
    fn snapshot_reflects_tree() {
        let mut h = History::default();
        let a = h.push(u("https://a/"), Some("A".into()));
        let b = h.push(u("https://b/"), None);
        h.go_back();
        let s = h.snapshot();
        assert_eq!(s.current, Some(a));
        assert!(!s.can_go_back);
        assert_eq!(s.forward.len(), 1);
        assert_eq!(s.forward[0].id, b);
        assert_eq!(s.entries.len(), 2);
        assert_eq!(s.entries[1].parent, Some(a));
        assert_eq!(s.entries[0].title.as_deref(), Some("A"));
    }

    #[test]
    fn replace_current_url_keeps_position() {
        let mut h = History::default();
        let a = h.push(u("https://a/"), None);
        h.replace_current_url(u("https://a/final"));
        assert_eq!(h.entry(a).unwrap().url, u("https://a/final"));
        assert_eq!(h.current(), Some(a));
    }

    /// a -> b -> c, back to a, then d: two branches under a, with d the preferred one.
    fn branched() -> History {
        let mut h = History::default();
        h.push(u("https://a/"), Some("A".into()));
        h.set_current_scroll(0, 120);
        h.push(u("https://b/"), Some("B".into()));
        h.push(u("https://c/"), None);
        h.set_current_scroll(5, 900);
        h.go_back();
        h.go_back();
        h.push(u("https://d/"), Some("D".into()));
        h
    }

    #[test]
    fn a_history_comes_back_the_same_from_json() {
        let h = branched();
        let json = serde_json::to_string(&h).unwrap();
        let back: History = serde_json::from_str(&json).unwrap();
        assert_eq!(back, h);
        assert_eq!(back.entry(HistoryEntryId(2)).unwrap().scroll, (5, 900));
        let mut back = back;
        back.go_back();
        assert_eq!(back.forward_targets(), vec![HistoryEntryId(3), HistoryEntryId(1)]);
    }

    #[test]
    fn a_damaged_history_is_an_error() {
        let json = serde_json::to_value(branched()).unwrap();
        let broken = |path: &str, value: serde_json::Value| {
            let mut json = json.clone();
            *json.pointer_mut(path).unwrap() = value;
            serde_json::from_value::<History>(json).unwrap_err().to_string()
        };
        assert!(broken("/entries/1/parent", 1.into()).contains("not before it"));
        assert!(broken("/entries/1/parent", 7.into()).contains("not before it"));
        assert!(broken("/entries/0/preferred_child", 2.into()).contains("not its child"));
        assert!(broken("/current", 4.into()).contains("does not exist"));
        assert!(broken("/entries/2/url", "not a url".into()).contains("entry 2"));
    }

    #[test]
    fn a_restored_post_answer_cannot_be_reached() {
        let mut h = History::default();
        h.push(u("https://form/"), None);
        let post = h.push(u("https://form/sent"), None);
        h.set_post(post, true);
        h.push(u("https://after/"), None);
        let (mut h, target) = h.restored();
        assert_eq!(target, Some(HistoryEntryId(2)));
        assert!(!h.entry(post).unwrap().navigable);
        assert_eq!(h.go_back(), Some(HistoryEntryId(0)));
        // Forward passes it, as back did.
        assert_eq!(h.forward_targets(), vec![HistoryEntryId(2)]);
        assert_eq!(h.go_forward(None), Some(HistoryEntryId(2)));
        assert_eq!(h.go_back(), Some(HistoryEntryId(0)));
        assert_eq!(h.go_forward(None), Some(HistoryEntryId(2)));
    }

    /// A long run of entries that cannot be reached is walked without recursion: a restored
    /// tree is as deep as its file says.
    #[test]
    fn forward_past_a_long_run_of_post_answers() {
        let mut h = History::default();
        h.push(Url::parse("https://a.example/").unwrap(), None);
        for i in 0..100_000 {
            let id = h.push(Url::parse(&format!("https://a.example/{i}")).unwrap(), None);
            h.set_post(id, true);
        }
        let (h, target) = h.restored();
        assert_eq!(target, Some(HistoryEntryId(0)));
        assert!(!h.can_go_forward());
        assert!(h.forward_targets().is_empty());
    }

    #[test]
    fn forward_past_a_post_answer_keeps_the_branch_last_taken() {
        let mut h = History::default();
        h.push(u("https://form/"), None);
        let post = h.push(u("https://form/sent"), None);
        h.set_post(post, true);
        h.push(u("https://a/"), None);
        h.go_back();
        h.push(u("https://b/"), None);
        let (mut h, _) = h.restored();
        h.go_back();
        assert_eq!(h.forward_targets(), vec![HistoryEntryId(3), HistoryEntryId(2)]);
        // Picking the other branch makes it the one a plain forward takes.
        assert_eq!(h.go_forward(Some(HistoryEntryId(2))), Some(HistoryEntryId(2)));
        h.go_back();
        assert_eq!(h.go_forward(None), Some(HistoryEntryId(2)));
    }

    #[test]
    fn a_jump_past_a_post_answer_keeps_its_branch() {
        // form -> sent (POST) -> a, and form -> sent2 (POST) -> b, the latter preferred.
        let mut h = History::default();
        h.push(u("https://form/"), None);
        let sent = h.push(u("https://form/sent"), None);
        h.set_post(sent, true);
        let a = h.push(u("https://a/"), None);
        h.go_back();
        h.go_back();
        let sent2 = h.push(u("https://form/sent2"), None);
        h.set_post(sent2, true);
        h.push(u("https://b/"), None);
        let (mut h, _) = h.restored();
        assert_eq!(h.go_to(a), Some(a));
        // Back skips the POST answer; forward goes the way the jump came.
        assert_eq!(h.go_back(), Some(HistoryEntryId(0)));
        assert_eq!(h.go_forward(None), Some(a));
    }

    #[test]
    fn a_tab_restored_on_a_post_answer_shows_the_page_before_it() {
        let mut h = History::default();
        h.push(u("https://form/"), None);
        let post = h.push(u("https://form/sent"), None);
        h.set_post(post, true);
        let (h, target) = h.restored();
        assert_eq!(target, Some(HistoryEntryId(0)));
        assert_eq!(h.current(), Some(HistoryEntryId(0)));
    }

    #[test]
    fn a_post_answer_with_nothing_before_it_restores_to_nothing() {
        let mut h = History::default();
        let post = h.push(u("https://form/sent"), None);
        h.set_post(post, true);
        let (h, target) = h.restored();
        assert_eq!(target, None);
        assert_eq!(h.len(), 1);
        assert!(!h.can_go_forward());

        let (empty, target) = History::default().restored();
        assert_eq!((empty.len(), target), (0, None));
    }

    #[test]
    fn a_restored_history_holds_no_document_of_the_tab_it_came_from() {
        let mut h = History::default();
        let page = h.push(u("https://a/"), None);
        let pushed = h.push(u("https://a/?step=1"), None);
        h.set_document(page, Some(1), None);
        h.set_document(pushed, Some(1), Some(0));
        let (h, _) = h.restored();
        for id in [page, pushed] {
            let entry = h.entry(id).expect("entry");
            assert_eq!((entry.document, entry.state), (None, None));
        }
    }
}
