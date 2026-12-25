//! The transfer list of one page, fetched from the list route and kept current by the
//! `transfers` topic in between.
//!
//! A fetch and the events race: the list can be served before or after an event that
//! arrives while the request runs. Changes received after a fetch started are therefore
//! kept and applied again on top of its result; the last event about a transfer is always
//! its newest state, because the daemon publishes every change.

use jiff::Timestamp;
use slskr_types::{
    transfer_query::{Searchable, TransferQuery},
    transfers::{Transfer, TransferDirection},
};

pub(super) struct LiveList {
    direction: TransferDirection,
    /// Whether the newest completed transfers are shown: only then do transfers that
    /// complete join the list (on later pages they belong to page one).
    first_page: bool,
    /// What the daemon searches the list for; other transfers stay out.
    query: TransferQuery,
    /// In the order of the list route: downloads as requested; uploads active first, then
    /// completed ones newest first.
    list: Vec<Transfer>,
    /// While a fetch runs: the changes received since it started, in the order received,
    /// by id (`None`: removed).
    since_fetch: Option<Vec<(String, Option<Transfer>)>>,
}

impl LiveList {
    pub(super) fn new(direction: TransferDirection) -> Self {
        Self {
            direction,
            first_page: true,
            query: TransferQuery::default(),
            list: Vec::new(),
            since_fetch: None,
        }
    }

    pub(super) fn list(&self) -> &[Transfer] {
        &self.list
    }

    pub(super) fn is_fetching(&self) -> bool {
        self.since_fetch.is_some()
    }

    /// A fetch of the first or a later page filtered by `query` starts; changes from now on
    /// are applied again on top of its result.
    pub(super) fn begin_fetch(&mut self, first_page: bool, query: TransferQuery) {
        self.first_page = first_page;
        self.query = query;
        self.since_fetch = Some(Vec::new());
    }

    /// The fetch failed or the list was unchanged (304): keep the current list.
    pub(super) fn end_fetch(&mut self) {
        self.since_fetch = None;
    }

    /// Replaces the list with a fetched one plus the changes received meanwhile.
    pub(super) fn finish_fetch(&mut self, mut list: Vec<Transfer>) {
        list.retain(|file| !file.removed);
        self.list = list;
        for (id, change) in self.since_fetch.take().unwrap_or_default() {
            match change {
                Some(file) => self.upsert(file),
                None => self.remove_one(&id),
            }
        }
    }

    /// Applies changed rows (`transfer_list`, `transfer_updated`) of this direction.
    pub(super) fn update(&mut self, files: &[Transfer]) {
        let direction = self.direction;
        for file in files.iter().filter(|file| file.direction == direction) {
            if let Some(changes) = &mut self.since_fetch {
                record(changes, &file.id, Some(file));
            }
            self.upsert(file.clone());
        }
    }

    /// Applies `transfer_removed`. Unknown ids are recorded too: the running fetch may
    /// still return them.
    pub(super) fn remove(&mut self, ids: &[String]) {
        for id in ids {
            if let Some(changes) = &mut self.since_fetch {
                record(changes, id, None);
            }
            self.remove_one(id);
        }
    }

    fn remove_one(&mut self, id: &str) {
        self.list.retain(|file| file.id != id);
    }

    fn upsert(&mut self, file: Transfer) {
        if !self
            .query
            .matches(&Searchable::new(&file), Timestamp::now())
        {
            return;
        }
        if file.removed {
            self.remove_one(&file.id);
            return;
        }
        let position = self.list.iter().position(|row| row.id == file.id);
        if position.is_none() && !self.first_page && file.state.is_complete() {
            return;
        }
        if self.direction == TransferDirection::Download {
            match position {
                Some(position) => self.list[position] = file,
                None => self.list.push(file),
            }
            return;
        }
        if let Some(position) = position {
            if self.list[position].state.is_complete() == file.state.is_complete() {
                self.list[position] = file;
                return;
            }
            self.list.remove(position);
        }
        // Active uploads come first; the newest completed one leads the rest.
        let boundary = self
            .list
            .iter()
            .position(|row| row.state.is_complete())
            .unwrap_or(self.list.len());
        self.list.insert(boundary, file);
    }
}

/// Keeps a change to replay. One that leaves the transfer's place in the list alone replaces
/// the previous one, so that progress does not pile up.
fn record(changes: &mut Vec<(String, Option<Transfer>)>, id: &str, change: Option<&Transfer>) {
    let place =
        |change: Option<&Transfer>| change.map(|file| (file.state.is_complete(), file.removed));
    match changes.iter_mut().rfind(|(known, _)| known == id) {
        Some((_, last)) if place(last.as_ref()) == place(change) => *last = change.cloned(),
        _ => changes.push((id.to_owned(), change.cloned())),
    }
}

#[cfg(test)]
mod tests {
    use slskr_types::transfers::TransferState;

    use super::*;

    fn transfer(id: &str, direction: TransferDirection, state: TransferState) -> Transfer {
        let file = serde_json::json!({
            "id": id,
            "username": "peer",
            "direction": direction,
            "filename": format!("dir\\{id}"),
            "size": 10,
            "state": state,
            "requested_at": Timestamp::now(),
        });
        serde_json::from_value(file).unwrap()
    }

    fn ids(live: &LiveList) -> Vec<&str> {
        live.list().iter().map(|file| file.id.as_str()).collect()
    }

    #[test]
    fn changes_during_a_fetch_survive_its_older_result() {
        use TransferState::*;
        let down = |id, state| transfer(id, TransferDirection::Download, state);
        let mut live = LiveList::new(TransferDirection::Download);
        live.begin_fetch(true, TransferQuery::default());
        assert!(live.is_fetching());
        // Events arrive while the request runs.
        live.update(&[down("b", InProgress)]);
        live.update(&[transfer("u", TransferDirection::Upload, InProgress)]);
        live.remove(&["a".into()]);
        live.finish_fetch(vec![down("a", Succeeded), down("b", QueuedRemotely)]);
        assert!(!live.is_fetching());
        assert_eq!(ids(&live), ["b"]);
        assert_eq!(live.list()[0].state, InProgress);

        // New transfers are appended, removed rows leave.
        live.update(&[down("c", QueuedLocally)]);
        let mut gone = down("b", Cancelled);
        gone.removed = true;
        live.update(&[gone]);
        assert_eq!(ids(&live), ["c"]);
    }

    #[test]
    fn changes_during_a_fetch_keep_their_order() {
        use TransferState::*;
        let names: Vec<String> = (0..20).map(|n| n.to_string()).collect();
        let mut live = LiveList::new(TransferDirection::Download);
        live.begin_fetch(true, TransferQuery::default());
        for state in [QueuedLocally, InProgress] {
            for id in &names {
                live.update(&[transfer(id, TransferDirection::Download, state)]);
            }
        }
        assert_eq!(live.since_fetch.as_ref().unwrap().len(), names.len());
        live.finish_fetch(Vec::new());
        assert_eq!(ids(&live), names);

        // The upload that completed last leads the completed ones.
        let up = |id, state| transfer(id, TransferDirection::Upload, state);
        let mut live = LiveList::new(TransferDirection::Upload);
        live.begin_fetch(true, TransferQuery::default());
        live.update(&[up("a", InProgress), up("b", InProgress)]);
        live.update(&[up("b", Succeeded)]);
        live.update(&[up("a", Succeeded)]);
        live.finish_fetch(vec![up("a", InProgress), up("b", InProgress)]);
        assert_eq!(ids(&live), ["a", "b"]);
    }

    #[test]
    fn events_about_transfers_outside_the_text_filter_stay_out() {
        use TransferState::*;
        let down = |id| transfer(id, TransferDirection::Download, InProgress);
        let mut live = LiveList::new(TransferDirection::Download);
        live.begin_fetch(true, "dir\\foo".into());
        live.update(&[down("other")]);
        live.finish_fetch(vec![down("foo")]);
        live.update(&[down("other"), down("Foo2")]);
        assert_eq!(ids(&live), ["foo", "Foo2"]);
    }

    #[test]
    fn uploads_keep_active_first_then_newest_completed() {
        use TransferState::*;
        let up = |id, state| transfer(id, TransferDirection::Upload, state);
        let mut live = LiveList::new(TransferDirection::Upload);
        live.begin_fetch(true, TransferQuery::default());
        live.finish_fetch(vec![up("a", InProgress), up("old", Succeeded)]);
        live.update(&[up("b", QueuedLocally)]);
        assert_eq!(ids(&live), ["a", "b", "old"]);
        live.update(&[up("a", Succeeded)]);
        assert_eq!(ids(&live), ["b", "a", "old"]);
        live.update(&[up("a", Succeeded)]);
        assert_eq!(ids(&live), ["b", "a", "old"]);
    }
}
