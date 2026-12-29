//! The exchange between two hosts. One calls and both get what they lack, so only one of them has to be reachable.

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::StatusCode;
use axum::middleware::{Next, from_fn_with_state};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Extension, Router};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use tokio::sync::mpsc::{Receiver, Sender};
use tokio::task::{AbortHandle, JoinSet};
use tokio::time::Instant;
use uuid::Uuid;

use crate::access::{Area, Level, is_token};
use crate::config::LazyStore;
use crate::error::without_secrets;
use crate::http::answer;
use crate::peer::{self, BODY_MAX, Identity, Line, Shown};
use crate::store::Store;
use crate::store::sync::{Counts, Cursor, Page, Peer, Taken};
use crate::{Error, Result};

/// Goes up with everything an older version would not understand, a new field or a new type of memory too.
const PROTOCOL: u64 = 1;

/// A host that does not answer is asked less often, but not so seldom that a laptop waits long after it woke up.
const PAUSE_MAX: Duration = Duration::from_secs(5 * 60);

/// Only `protocol` keeps its name and meaning in every version.
#[derive(Serialize, Deserialize)]
struct Hello {
    protocol: u64,
    /// What the caller lets the other host read.
    offers: Vec<Area>,
    /// How far the caller has read the other host's log.
    read: Vec<(Area, Cursor)>,
}

#[derive(Serialize, Deserialize)]
struct Welcome {
    /// What the caller may read, and where the log of each ends.
    gives: Vec<(Area, Cursor)>,
    /// Which of the offers are taken, and how far they were read.
    takes: Vec<(Area, Cursor)>,
}

#[derive(Serialize, Deserialize)]
struct Pull {
    area: Area,
    after: Cursor,
    whole: BTreeSet<Uuid>,
}

#[derive(Serialize, Deserialize)]
struct Join {
    protocol: u64,
    code: String,
}

/// What one exchange has moved.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Exchanged {
    pub received: Counts,
    pub sent: Counts,
    /// What did not get through, and why. The rest did.
    pub failed: Vec<String>,
}

/// The code to hand to the other host: a secret for one use, and the key by which it recognizes this host.
pub async fn pair(store: &Store, identity: &Identity, name: &str, area: Area, level: Level) -> Result<String> {
    Ok(format!("{}.{}", store.invite(name, area, level).await?, identity.fingerprint()))
}

/// Joins the host that made the code. Safe to repeat with the same code.
pub async fn add(
    store: &Store,
    identity: &Identity,
    (name, url): (&str, &str),
    code: &str,
    (area, level): (Area, Level),
) -> Result<()> {
    peer::address(url)?;
    let parts = code.trim().split_once('.').filter(|(secret, key)| is_token(secret) && key.len() == 64);
    let (secret, key) = parts.ok_or_else(|| Error::invalid("code", "it is not one of `lams peer pair`"))?;
    store.check_peer_name(name).await?;
    let mut line = Line::open(identity, url, key).await?;
    let _: Value = line.ask("/sync/pair", &Join { protocol: PROTOCOL, code: secret.into() }).await?;
    store.add_peer(name, url, key, area, level).await
}

/// Exchanges everything both sides allow, and tells what did not work. With `anew` it compares all there is, also what
/// was refused before.
pub async fn exchange(owner: &Store, directory: &Path, peer: &Peer, anew: bool) -> Exchanged {
    let mut exchanged = Exchanged::default();
    let ended = try_exchange(owner, directory, peer, anew, &mut exchanged).await;
    exchanged.failed.extend(ended.err().map(|error| error.to_string()));
    let error = Some(exchanged.failed.join("; ")).filter(|failed| !failed.is_empty());
    let noted = owner.note_exchange(peer, error).await;
    exchanged.failed.extend(noted.err().map(|error| error.to_string()));
    exchanged
}

/// An error in one area does not stop the others. The last one returned is what ended the exchange as a whole.
async fn try_exchange(
    owner: &Store,
    directory: &Path,
    peer: &Peer,
    anew: bool,
    exchanged: &mut Exchanged,
) -> Result<()> {
    let identity = Identity::of(directory)?;
    let open = async || Line::open(&identity, &peer.url, &peer.fingerprint).await;
    let store = owner.clone().acting_as(peer.caller());
    let mut line = open().await?;
    let offers = store.readable().await?;
    let hello = async || {
        let (offers, read) = (offers.clone(), store.all_read_until().await?);
        Ok::<_, Error>(Hello { protocol: PROTOCOL, offers, read })
    };
    let welcome: Welcome = line.ask("/sync/hello", &hello().await?).await?;
    let mut moved = false;
    for (area, end) in welcome.gives {
        let wanted = store.may_write(area).await?;
        let from = if anew { Cursor::default() } else { store.read_until(area).await? };
        if !wanted || from == end {
            continue;
        }
        moved = true;
        let received = &mut exchanged.received;
        let carried = carry(Side::There(&mut line), Side::Here(&store), area, from, received).await;
        if let Err(error) = carried {
            exchanged.failed.push(format!("{}: {error}", String::from(area)));
            // The answer of a page that took too long may still come, and it would be taken for the next one.
            line = open().await?;
        }
    }
    for (area, read) in welcome.takes {
        // Only what was offered, whatever the other side answers.
        if !offers.contains(&area) {
            continue;
        }
        let from = if anew { Cursor::default() } else { read };
        let is_new = from != store.last_change(area).await?;
        if !is_new {
            store.note_given(area, from.seq).await?;
            continue;
        }
        let sent = &mut exchanged.sent;
        let carried = carry(Side::Here(&store), Side::There(&mut line), area, from, sent).await;
        match carried {
            Ok(until) => store.note_given(area, until.seq).await?,
            Err(error) => {
                exchanged.failed.push(format!("{}: {error}", String::from(area)));
                line = open().await?;
            }
        }
    }
    if moved {
        // The other host learns how far we have got now, and not only at the next exchange.
        let _: Welcome = line.ask("/sync/hello", &hello().await?).await?;
    }
    Ok(())
}

enum Side<'a> {
    Here(&'a Store),
    There(&'a mut Line),
}

impl Side<'_> {
    async fn page(&mut self, area: Area, after: &Cursor, whole: &BTreeSet<Uuid>) -> Result<Option<Page>> {
        match self {
            Self::Here(store) => store.page(area, after, whole).await,
            Self::There(line) => {
                line.ask("/sync/pull", &Pull { area, after: after.clone(), whole: whole.clone() }).await
            }
        }
    }

    async fn take(&mut self, page: &Page) -> Result<Taken> {
        match self {
            Self::Here(store) => store.take(page).await,
            Self::There(line) => line.ask("/sync/push", page).await,
        }
    }
}

/// How often in a row an answer may be something else than progress, before it is taken for a fault of the other host.
const SETBACKS_MAX: usize = 10;

/// Page after page until there is nothing more; returns where that is. Stopped at any point, the next exchange goes on
/// from there.
async fn carry(mut from: Side<'_>, mut to: Side<'_>, area: Area, start: Cursor, counts: &mut Counts) -> Result<Cursor> {
    let strange = |reason: &str| Error::invalid("page", reason);
    let mut setbacks = 0;
    let mut whole = BTreeSet::new();
    let mut reached = start.clone();
    let mut next = Some(start);
    while let Some(after) = next {
        setbacks += 1;
        if setbacks > SETBACKS_MAX {
            return Err(strange("the hosts do not agree where to go on"));
        }
        let page = from.page(area, &after, &whole).await?;
        let Some(page) = page else {
            // The cursor is not of that log: one of the hosts was restored from a backup.
            if after == Cursor::default() {
                return Err(strange("the log has no beginning"));
            }
            next = Some(Cursor::default());
            continue;
        };
        if page.area != area || page.after != after {
            return Err(strange("it is not the one that was asked for"));
        }
        let taken = to.take(&page).await?;
        next = match taken {
            Taken::Done(done) => {
                *counts += done;
                setbacks = 0;
                whole.clear();
                if page.left > 0 && page.until.seq <= after.seq {
                    return Err(strange("there is more, but it does not come"));
                }
                reached = page.until.clone();
                (page.left > 0).then_some(page.until)
            }
            Taken::Wanted(more) => {
                if more.is_subset(&whole) {
                    return Err(strange("a memory comes without its history"));
                }
                whole.extend(more);
                Some(after)
            }
            // Another exchange with the same host is at work, and it has got further.
            Taken::Elsewhere(read) => Some(read),
        };
    }
    Ok(reached)
}

/// What the other hosts can ask of this one.
pub fn router(store: Arc<LazyStore>, arrived: Sender<()>) -> Router {
    Router::new()
        .route("/sync/hello", post(hello))
        .route("/sync/pull", post(pull))
        .route("/sync/push", post(push))
        .layer(Extension(arrived))
        .layer(DefaultBodyLimit::max(BODY_MAX))
        .layer(from_fn_with_state(store.clone(), known))
        // The one door for a host that is not known yet.
        .route("/sync/pair", post(join).layer(DefaultBodyLimit::max(1024)))
        .fallback(async || {
            let nothing = answer(&Err(Error::invalid("path", "there is nothing here")));
            (StatusCode::NOT_FOUND, nothing).into_response()
        })
        .with_state(store)
}

/// Before the body is read: a stranger has nothing to send.
async fn known(
    State(store): State<Arc<LazyStore>>,
    Extension(shown): Extension<Shown>,
    mut request: Request,
    next: Next,
) -> Response {
    let peer = async { store.get().await?.clone().as_peer(&shown.fingerprint).await };
    match peer.await {
        Ok(peer) => {
            shown.is_known.store(true, Ordering::Relaxed);
            request.extensions_mut().insert(peer);
            next.run(request).await
        }
        Err(error) => answer(&Err(error)),
    }
}

fn read<T: DeserializeOwned>(body: &[u8]) -> Result<T> {
    serde_json::from_slice(body).map_err(|error| Error::invalid("body", without_secrets(&error.to_string())))
}

/// Before anything else of the body is looked at: the rest may have another shape.
fn read_versioned<T: DeserializeOwned>(body: &[u8]) -> Result<T> {
    let there = read::<Value>(body)?["protocol"].as_u64().unwrap_or_default();
    if there != PROTOCOL {
        return Err(Error::ProtocolMismatch { here: PROTOCOL, there });
    }
    read(body)
}

async fn join(State(store): State<Arc<LazyStore>>, Extension(shown): Extension<Shown>, body: Bytes) -> Response {
    let joined = async {
        let asked: Join = read_versioned(&body)?;
        store.get().await?.join(&asked.code, &shown.fingerprint).await?;
        Ok(json!({ "joined": true }))
    };
    answer(&joined.await)
}

async fn hello(Extension(store): Extension<Store>, body: Bytes) -> Response {
    let welcomed = async {
        let hello: Hello = read_versioned(&body)?;
        let mut welcome = Welcome { gives: Vec::new(), takes: Vec::new() };
        for area in store.readable().await? {
            let read = hello.read.iter().find(|read| read.0 == area);
            store.note_given(area, read.map_or(0, |read| read.1.seq)).await?;
            welcome.gives.push((area, store.last_change(area).await?));
        }
        for area in hello.offers {
            let wanted = store.may_write(area).await?;
            if wanted {
                welcome.takes.push((area, store.read_until(area).await?));
            }
        }
        Ok(json!(welcome))
    };
    answer(&welcomed.await)
}

async fn pull(Extension(store): Extension<Store>, body: Bytes) -> Response {
    let page = async {
        let asked: Pull = read(&body)?;
        Ok(json!(store.page(asked.area, &asked.after, &asked.whole).await?))
    };
    answer(&page.await)
}

async fn push(Extension(store): Extension<Store>, Extension(arrived): Extension<Sender<()>>, body: Bytes) -> Response {
    let taken = async {
        let taken = store.take(&read(&body)?).await?;
        if matches!(taken, Taken::Done(counts) if counts.revisions > 0) {
            // Full means that somebody is about to look anyway.
            _ = arrived.try_send(());
        }
        Ok(json!(taken))
    };
    answer(&taken.await)
}

/// When a peer is called next, and how often it has failed in a row.
struct Turn {
    due: Instant,
    failures: u32,
    /// The latest call. While it lasts there is no other, and a slow host does not keep the others waiting.
    call: Option<AbortHandle>,
}

impl Turn {
    fn has_come(&self) -> bool {
        self.due <= Instant::now() && self.call.as_ref().is_none_or(AbortHandle::is_finished)
    }
}

/// Calls every peer that has a URL, again and again, until nobody waits for what arrives.
pub async fn keep_up(store: Arc<LazyStore>, directory: PathBuf, every: Duration, arrived: Sender<()>) {
    let mut turns: HashMap<Uuid, Turn> = HashMap::new();
    let mut calls: JoinSet<(Uuid, Exchanged)> = JoinSet::new();
    let mut ticks = tokio::time::interval(every.min(Duration::from_secs(5)));
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    while !arrived.is_closed() {
        ticks.tick().await;
        while let Some(ended) = calls.try_join_next() {
            let Ok((id, exchanged)) = ended else { continue };
            if exchanged.received.revisions > 0 {
                _ = arrived.try_send(());
            }
            let Some(turn) = turns.get_mut(&id) else { continue };
            if exchanged.failed.is_empty() {
                turn.failures = 0;
            }
            turn.due = Instant::now() + pause(every, turn.failures);
        }
        // Without the database there is nothing to exchange. The agents are told by their own calls.
        let peers = async { store.get().await?.peers_to_call().await };
        let (Ok(peers), Some(owner)) = (peers.await, store.get().await.ok()) else { continue };
        for peer in peers {
            let turn = turns.entry(peer.id).or_insert(Turn { due: Instant::now(), failures: 0, call: None });
            if turn.has_come() {
                let (owner, directory) = (owner.clone(), directory.clone());
                let call = async move { (peer.id, exchange(&owner, &directory, &peer, false).await) };
                // Until it says otherwise the call has failed.
                turn.failures += 1;
                turn.due = Instant::now() + pause(every, turn.failures);
                turn.call = Some(calls.spawn(call));
            }
        }
    }
}

/// Twice as long after every failure, and a little different each time, so that hosts do not call in step.
fn pause(every: Duration, failures: u32) -> Duration {
    let longer = every.saturating_mul(1 << failures.min(10)).min(PAUSE_MAX.max(every));
    let share = f64::from(Uuid::new_v4().as_bytes()[0]) / 255.0;
    longer.mul_f64(0.9 + 0.2 * share)
}

/// Gives a meaning to what other hosts have sent. Without the model the search by words finds it all the same.
pub async fn understand(store: Arc<LazyStore>, mut arrivals: Receiver<()>) {
    while let Some(()) = arrivals.recv().await {
        let store = store.get().await;
        if let Ok(store) = store {
            _ = store.reindex().await;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_silent_host_is_asked_less_often_but_not_forgotten() {
        let minute = Duration::from_secs(60);
        for _ in 0..50 {
            assert!((54..=66).contains(&pause(minute, 0).as_secs()));
            assert!((108..=132).contains(&pause(minute, 1).as_secs()));
            assert!((270..=330).contains(&pause(minute, 40).as_secs()));
            assert!((3240..=3960).contains(&pause(minute * 60, 40).as_secs()));
        }
    }
}
