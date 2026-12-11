//! Backs off uploads of a file that keep failing for the same user.
//!
//! Some peers re-queue a file the moment an upload of it fails, and then fail it again
//! the same way: they close the file connection before sending the resume offset, reject
//! the request, or drop the transfer after a few seconds and ask for it again from byte
//! 0. Left alone that loops every few seconds for days, and each round costs a peer
//! connection, a stored transfer row and often a slot that another user could have used.
//! (One such peer accounted for over a third of a long-running database.)
//!
//! After [`FREE_FAILURES`] failures in a row, the next attempt waits in the queue: one
//! minute, doubling up to an hour. The peer sees the file stay queued, so it stops
//! re-queuing. A success, or a failure that resumed past where the last one ended, clears
//! the record.
//!
//! A user whose uploads fail [`FREE_USER_FAILURES`] times in a row, across all their
//! files, with no success between, is held the same way as a whole: the queue starts
//! none of their files until the delay has passed, then one, and a success clears it.
//! Their queued files show the end of the hold as `next_attempt_at`.
//! Peers that went offline, whose client hangs, or that abort every file would otherwise
//! fail each queued file in turn (two free failures per file of a 16-track album is 32
//! errors in a minute). On two days of live logs this would have avoided about 60% of
//! failed uploads while delaying 10 successful ones. Failures on this side (the shared
//! file changed, the server connection was down) count for neither.
//!
//! For the automatic ban, a file is *looping* once the peer has aborted it (accepted the
//! upload, then closed the connection before asking for any data) [`LOOP_FAILURES`]
//! times over at least [`LOOP_DURATION`], with no upload to that user succeeding since
//! the first. In past data only clients stuck for days matched this; bursts that stop
//! within hours do not, and the backoff alone handles them. Failures to reach the peer,
//! refusals, timeouts, connections dropped mid-file and failures reading the file here
//! never count, and any successful upload to the user clears every count.
//! [`UploadBackoff::looping_files`] counts a user's looping files.
//!
//! A peer refuses an upload as "Cancelled" when it no longer has that download (Soulseek.NET
//! and slskd do). After [`DROP_AFTER_REFUSALS`] such refusals with no success between,
//! the peer has evidently dropped the rest of its queue too:
//! [`UploadBackoff::refused`] says so, and the caller cancels the user's other queued
//! files instead of offering them one per hold.

use std::{collections::HashMap, time::Duration};

use jiff::Timestamp;
use slskr_types::transfers::{Transfer, TransferState};
use tokio::time::Instant;

/// Failures in a row that are retried at once, as transient errors usually are.
const FREE_FAILURES: u32 = 2;
/// Failures in a row across a user's files, with no success, before the user is held.
const FREE_USER_FAILURES: u32 = 5;
const BASE_DELAY: Duration = Duration::from_mins(1);
const MAX_DELAY: Duration = Duration::from_hours(1);
/// A record with no failure for this long is forgotten.
const FORGET_AFTER: Duration = Duration::from_hours(6);
/// Peer aborts, with no success for the user since, after which a file can count as looping.
pub(super) const LOOP_FAILURES: u32 = 20;
/// How long a file must have been aborted without a success for the user to count as looping.
pub(super) const LOOP_DURATION: Duration = Duration::from_hours(24);
/// "Cancelled" refusals, with no success between, after which the rest of a user's queue is dropped.
const DROP_AFTER_REFUSALS: u32 = 3;

struct Strikes {
    failures: u32,
    /// Times the peer accepted this upload and then aborted it, since the last success
    /// for the user.
    aborts: u32,
    /// When the first of `aborts` happened.
    aborting_since: Option<Instant>,
    last: Instant,
    /// The furthest byte any failed attempt reached.
    reached: u64,
}

/// A user's failures in a row, across files.
struct Streak {
    failures: u32,
    last: Instant,
    /// `last` on the wall clock, for the time shown to users.
    last_at: Timestamp,
    /// "Cancelled" refusals since the last success (see [`DROP_AFTER_REFUSALS`]).
    refusals: u32,
}

#[derive(Default)]
pub(super) struct UploadBackoff {
    files: HashMap<(String, String), Strikes>,
    users: HashMap<String, Streak>,
}

impl UploadBackoff {
    /// How long the next upload of `filename` to `username` should wait, if at all.
    pub(super) fn delay(&self, username: &str, filename: &str) -> Option<Duration> {
        let strikes = self
            .files
            .get(&(username.to_owned(), filename.to_owned()))?;
        remaining(backoff(strikes.failures, FREE_FAILURES)?, strikes.last)
    }

    /// How long until any upload to `username` may start, if they are held.
    pub(super) fn user_delay(&self, username: &str) -> Option<Duration> {
        let streak = self.users.get(username)?;
        remaining(backoff(streak.failures, FREE_USER_FAILURES)?, streak.last)
    }

    /// When the hold on `username` ends, if they are held.
    pub(super) fn user_held_until(&self, username: &str) -> Option<Timestamp> {
        let streak = self.users.get(username)?;
        self.user_delay(username)?;
        streak
            .last_at
            .checked_add(backoff(streak.failures, FREE_USER_FAILURES)?)
            .ok()
    }

    /// Whether `username` refused enough uploads in a row as "Cancelled" that their other
    /// queued files should be dropped; if so, starts the count again.
    pub(super) fn refused(&mut self, username: &str) -> bool {
        let Some(streak) = self.users.get_mut(username) else {
            return false;
        };
        let due = streak.refusals >= DROP_AFTER_REFUSALS;
        if due {
            streak.refusals = 0;
        }
        due
    }

    /// Records how an upload ended; `offset` is where the peer asked it to start,
    /// `aborted` whether the peer accepted the upload and then dropped it, `local`
    /// whether it failed on this side, and `dropped` whether the peer refused it as
    /// "Cancelled".
    pub(super) fn record(
        &mut self,
        t: &Transfer,
        offset: u64,
        aborted: bool,
        local: bool,
        dropped: bool,
    ) {
        let key = (t.username.clone(), t.filename.clone());
        match t.state {
            TransferState::Succeeded => {
                self.files.remove(&key);
                self.users.remove(&t.username);
                // A user who gets files is not abusing the queue.
                for ((user, _), strikes) in &mut self.files {
                    if *user == t.username {
                        strikes.aborts = 0;
                        strikes.aborting_since = None;
                    }
                }
            }
            // Cancelled here: not the peer failing.
            TransferState::Cancelled => {}
            _ if local => {}
            _ => {
                // `bytes_transferred` counts from the start of the file.
                let reached = t.bytes_transferred.max(offset);
                let streak = self.users.entry(t.username.clone()).or_insert(Streak {
                    failures: 0,
                    last: Instant::now(),
                    last_at: Timestamp::now(),
                    refusals: 0,
                });
                if dropped {
                    streak.refusals = streak.refusals.saturating_add(1);
                }
                let strikes = self.files.entry(key).or_insert(Strikes {
                    failures: 0,
                    aborts: 0,
                    aborting_since: None,
                    last: Instant::now(),
                    reached: 0,
                });
                // A peer that resumes past where it stopped is making progress, however
                // often it fails. One that starts over from 0 is not.
                if offset > 0 && reached > strikes.reached {
                    strikes.failures = 0;
                    strikes.aborts = 0;
                    strikes.aborting_since = None;
                    streak.failures = 0;
                }
                streak.failures = streak.failures.saturating_add(1);
                streak.last = Instant::now();
                streak.last_at = Timestamp::now();
                strikes.failures = strikes.failures.saturating_add(1);
                if aborted {
                    strikes.aborts = strikes.aborts.saturating_add(1);
                    strikes.aborting_since.get_or_insert_with(Instant::now);
                }
                strikes.reached = strikes.reached.max(reached);
                strikes.last = Instant::now();
            }
        }
    }

    /// Files of `username` whose uploads are looping (see [`LOOP_FAILURES`]).
    pub(super) fn looping_files(&self, username: &str) -> usize {
        self.files
            .iter()
            .filter(|((user, _), strikes)| {
                user == username
                    && strikes.aborts >= LOOP_FAILURES
                    && strikes
                        .aborting_since
                        .is_some_and(|since| since.elapsed() >= LOOP_DURATION)
            })
            .count()
    }

    /// Forgets `username`, once banned.
    pub(super) fn forget(&mut self, username: &str) {
        self.files.retain(|(user, _), _| user != username);
        self.users.remove(username);
    }

    /// Moves every abort streak of `username` `by` into the past.
    #[cfg(test)]
    pub(super) fn backdate(&mut self, username: &str, by: Duration) {
        for ((user, _), strikes) in &mut self.files {
            if user == username {
                strikes.aborting_since = strikes.aborting_since.map(|since| since - by);
            }
        }
    }

    /// Every record, on the wall clock, to be kept across a restart ([`Self::restore`]):
    /// otherwise a restart offers every held user and file again at once.
    pub(super) fn save(&self) -> Vec<Saved> {
        let files = self
            .files
            .iter()
            .map(|((username, filename), strikes)| Saved {
                username: username.clone(),
                filename: Some(filename.clone()),
                failures: strikes.failures,
                refusals: 0,
                aborts: strikes.aborts,
                aborting_since: strikes.aborting_since.map(wall_clock),
                reached: strikes.reached,
                last: wall_clock(strikes.last),
            });
        let users = self.users.iter().map(|(username, streak)| Saved {
            username: username.clone(),
            filename: None,
            failures: streak.failures,
            refusals: streak.refusals,
            aborts: 0,
            aborting_since: None,
            reached: 0,
            // The delay runs from the monotonic time.
            last: wall_clock(streak.last),
        });
        files.chain(users).collect()
    }

    /// Takes back the records [`Self::save`] kept; old ones are pruned as usual.
    pub(super) fn restore(&mut self, saved: Vec<Saved>) {
        for record in saved {
            let Some(last) = monotonic(record.last) else {
                continue;
            };
            match record.filename {
                Some(filename) => {
                    self.files.insert(
                        (record.username, filename),
                        Strikes {
                            failures: record.failures,
                            aborts: record.aborts,
                            aborting_since: record.aborting_since.and_then(monotonic),
                            last,
                            reached: record.reached,
                        },
                    );
                }
                None => {
                    self.users.insert(
                        record.username,
                        Streak {
                            failures: record.failures,
                            last,
                            last_at: record.last,
                            refusals: record.refusals,
                        },
                    );
                }
            }
        }
        self.prune();
    }

    pub(super) fn prune(&mut self) {
        self.files
            .retain(|_, strikes| strikes.last.elapsed() < FORGET_AFTER);
        self.users
            .retain(|_, streak| streak.last.elapsed() < FORGET_AFTER);
    }
}

/// A record of [`UploadBackoff`] kept across a restart: a file's strikes, or (without a
/// `filename`) a user's streak across files.
#[derive(Clone, Debug, PartialEq)]
pub(super) struct Saved {
    pub username: String,
    pub filename: Option<String>,
    pub failures: u32,
    pub refusals: u32,
    pub aborts: u32,
    pub aborting_since: Option<Timestamp>,
    pub reached: u64,
    pub last: Timestamp,
}

/// When `instant` was, on the wall clock.
fn wall_clock(instant: Instant) -> Timestamp {
    Timestamp::now()
        .checked_sub(instant.elapsed())
        .unwrap_or(Timestamp::UNIX_EPOCH)
}

/// `time` as an instant: as long before now as it was (now for a time ahead, after the
/// clock went back); `None` before the monotonic clock began (the machine booted since).
fn monotonic(time: Timestamp) -> Option<Instant> {
    let ago = Timestamp::now()
        .duration_since(time)
        .try_into()
        .unwrap_or(Duration::ZERO);
    Instant::now().checked_sub(ago)
}

/// What is left of `wait` since `since`, if anything.
fn remaining(wait: Duration, since: Instant) -> Option<Duration> {
    wait.checked_sub(since.elapsed())
        .filter(|wait| !wait.is_zero())
}

/// The delay after `failures` in a row, once more than `free`.
fn backoff(failures: u32, free: u32) -> Option<Duration> {
    let over = failures.checked_sub(free)?;
    Some(
        BASE_DELAY
            .saturating_mul(1_u32 << over.min(16))
            .min(MAX_DELAY),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use slskr_types::transfers::TransferDirection;

    const USER: &str = "peer";
    const FILE: &str = "music\\a.flac";

    /// An upload of `file` to [`USER`] that ended in `state`.
    fn ended(file: &str, state: TransferState) -> Transfer {
        let mut t =
            super::super::new_transfer(TransferDirection::Upload, USER, file.into(), 100, None);
        t.state = state;
        t
    }

    fn end(backoff: &mut UploadBackoff, state: TransferState, offset: u64, bytes: u64) {
        let mut t = ended(FILE, state);
        t.bytes_transferred = offset + bytes;
        backoff.record(&t, offset, true, false, false);
    }

    #[test]
    fn backoff_starts_after_the_free_failures_and_doubles_to_a_cap() {
        let backoff = |failures| backoff(failures, FREE_FAILURES);
        assert_eq!(backoff(0), None);
        assert_eq!(backoff(1), None);
        assert_eq!(backoff(2), Some(Duration::from_secs(60)));
        assert_eq!(backoff(3), Some(Duration::from_secs(120)));
        assert_eq!(backoff(8), Some(Duration::from_secs(3600)));
        assert_eq!(backoff(u32::MAX), Some(Duration::from_secs(3600)));
    }

    /// A restart keeps held users and files held, as long as they were left to wait, and
    /// forgets what was already old.
    #[tokio::test(start_paused = true)]
    async fn holds_survive_a_save_and_restore() {
        let mut backoff = UploadBackoff::default();
        for file in ["a", "b", "c", "d", "e", "f"] {
            let t = ended(file, TransferState::Rejected);
            backoff.record(&t, 0, false, false, true);
        }
        end(&mut backoff, TransferState::Errored, 0, 0);
        end(&mut backoff, TransferState::Errored, 0, 0);
        tokio::time::advance(Duration::from_secs(30)).await;
        let held = (backoff.user_delay(USER), backoff.delay(USER, FILE));
        assert!(held.0.is_some() && held.1.is_some());

        let mut saved = backoff.save();
        saved.push(Saved {
            username: "old".into(),
            filename: None,
            failures: 50,
            refusals: 0,
            aborts: 0,
            aborting_since: None,
            reached: 0,
            last: Timestamp::now() - FORGET_AFTER - Duration::from_secs(1),
        });
        let mut restored = UploadBackoff::default();
        restored.restore(saved);
        let secs = |delay: Option<Duration>| delay.map(|delay| delay.as_secs_f64().round());
        assert_eq!(secs(restored.user_delay(USER)), secs(held.0));
        assert_eq!(secs(restored.delay(USER, FILE)), secs(held.1));
        assert_eq!(restored.user_delay("old"), None);
        // The "Cancelled" refusals carry over too.
        assert!(restored.refused(USER));
    }

    #[tokio::test(start_paused = true)]
    async fn repeated_failures_delay_the_file_until_a_success() {
        let mut backoff = UploadBackoff::default();
        end(&mut backoff, TransferState::Errored, 0, 0);
        assert_eq!(backoff.delay(USER, FILE), None);
        end(&mut backoff, TransferState::Rejected, 0, 0);
        assert_eq!(backoff.delay(USER, FILE), Some(Duration::from_secs(60)));
        assert_eq!(backoff.delay(USER, "music\\b.flac"), None);
        assert_eq!(backoff.delay("other", FILE), None);

        tokio::time::advance(Duration::from_secs(45)).await;
        assert_eq!(backoff.delay(USER, FILE), Some(Duration::from_secs(15)));
        tokio::time::advance(Duration::from_secs(15)).await;
        assert_eq!(backoff.delay(USER, FILE), None);

        end(&mut backoff, TransferState::TimedOut, 0, 0);
        assert_eq!(backoff.delay(USER, FILE), Some(Duration::from_secs(120)));
        end(&mut backoff, TransferState::Cancelled, 0, 0);
        assert_eq!(backoff.delay(USER, FILE), Some(Duration::from_secs(120)));
        end(&mut backoff, TransferState::Succeeded, 0, 100);
        assert_eq!(backoff.delay(USER, FILE), None);
        assert!(backoff.files.is_empty() && backoff.users.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn restarting_from_zero_is_not_progress_but_resuming_further_is() {
        let mut backoff = UploadBackoff::default();
        for bytes in [30, 40, 35] {
            end(&mut backoff, TransferState::Errored, 0, bytes);
        }
        assert!(backoff.delay(USER, FILE).is_some());
        end(&mut backoff, TransferState::Errored, 40, 20);
        assert_eq!(backoff.delay(USER, FILE), None);
        end(&mut backoff, TransferState::Errored, 40, 10);
        assert!(backoff.delay(USER, FILE).is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn quiet_records_are_forgotten() {
        let mut backoff = UploadBackoff::default();
        end(&mut backoff, TransferState::Errored, 0, 0);
        tokio::time::advance(FORGET_AFTER).await;
        backoff.prune();
        assert!(backoff.files.is_empty() && backoff.users.is_empty());
    }

    #[test]
    fn files_loop_only_on_peer_aborts_with_no_success_for_the_user() {
        let mut backoff = UploadBackoff::default();
        let end = |backoff: &mut UploadBackoff, file: &str, state, aborted| {
            backoff.record(&ended(file, state), 0, aborted, false, false);
        };
        for _ in 0..LOOP_FAILURES {
            end(&mut backoff, "a", TransferState::Errored, true);
            // Unreachable or timed out: never counts.
            end(&mut backoff, "b", TransferState::TimedOut, false);
        }
        end(&mut backoff, "c", TransferState::Errored, true);
        // Enough aborts, but not for long enough yet.
        assert_eq!(backoff.looping_files(USER), 0);
        backoff.backdate(USER, LOOP_DURATION);
        assert_eq!(backoff.looping_files(USER), 1);
        assert_eq!(backoff.looping_files("other"), 0);

        // Any file reaching the user clears every count.
        end(&mut backoff, "d", TransferState::Succeeded, false);
        assert_eq!(backoff.looping_files(USER), 0);
        end(&mut backoff, "a", TransferState::Errored, true);
        assert_eq!(backoff.looping_files(USER), 0);

        backoff.forget(USER);
        assert!(backoff.files.is_empty() && backoff.users.is_empty());
    }

    #[tokio::test(start_paused = true)]
    async fn a_user_failing_every_file_is_held_until_the_delay_or_a_success() {
        let mut backoff = UploadBackoff::default();
        let end = |backoff: &mut UploadBackoff, file: &str, state, local| {
            backoff.record(&ended(file, state), 0, false, local, false);
        };
        for n in 0..FREE_USER_FAILURES - 1 {
            end(
                &mut backoff,
                &format!("f{n}"),
                TransferState::Errored,
                false,
            );
        }
        // Failures on this side and cancellations do not count.
        end(&mut backoff, "x", TransferState::Errored, true);
        end(&mut backoff, "y", TransferState::Cancelled, false);
        assert_eq!(backoff.user_delay(USER), None);
        end(&mut backoff, "z", TransferState::TimedOut, false);
        assert_eq!(backoff.user_delay(USER), Some(Duration::from_secs(60)));
        assert_eq!(backoff.user_delay("other"), None);
        tokio::time::advance(Duration::from_secs(60)).await;
        assert_eq!(backoff.user_delay(USER), None);
        end(&mut backoff, "z", TransferState::TimedOut, false);
        assert_eq!(backoff.user_delay(USER), Some(Duration::from_secs(120)));
        end(&mut backoff, "w", TransferState::Succeeded, false);
        assert_eq!(backoff.user_delay(USER), None);
    }

    #[tokio::test(start_paused = true)]
    async fn a_held_user_shows_when_the_hold_ends() {
        let mut backoff = UploadBackoff::default();
        assert_eq!(backoff.user_held_until(USER), None);
        for n in 0..FREE_USER_FAILURES {
            let t = ended(&format!("f{n}"), TransferState::Errored);
            backoff.record(&t, 0, false, false, false);
        }
        let until = backoff.user_held_until(USER).expect("held");
        let last = backoff.users[USER].last_at;
        assert_eq!(until, last.checked_add(BASE_DELAY).unwrap());
        tokio::time::advance(BASE_DELAY).await;
        assert_eq!(backoff.user_held_until(USER), None);
    }

    #[test]
    fn cancelled_refusals_without_a_success_drop_the_queue_once() {
        let mut backoff = UploadBackoff::default();
        let end = |backoff: &mut UploadBackoff, state, dropped| {
            backoff.record(&ended(FILE, state), 0, false, false, dropped);
        };
        for _ in 0..DROP_AFTER_REFUSALS - 1 {
            end(&mut backoff, TransferState::Rejected, true);
            // Other failures neither count nor reset the count.
            end(&mut backoff, TransferState::Errored, false);
        }
        assert!(!backoff.refused(USER));
        end(&mut backoff, TransferState::Rejected, true);
        assert!(backoff.refused(USER));
        assert!(!backoff.refused(USER), "the count starts again");

        for _ in 0..DROP_AFTER_REFUSALS - 1 {
            end(&mut backoff, TransferState::Rejected, true);
        }
        end(&mut backoff, TransferState::Succeeded, false);
        end(&mut backoff, TransferState::Rejected, true);
        assert!(!backoff.refused(USER), "a success clears the count");
        assert!(!backoff.refused("other"));
    }
}
