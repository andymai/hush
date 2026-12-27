//! Pause the media players while a take records, and resume them after.
//!
//! Players speak MPRIS on the session bus. When a take goes live, Hush pauses
//! each player that plays and keeps its bus name. When the take ends, Hush
//! resumes only those players, and only when they are still paused. A player
//! that the user paused before the take, or stopped during it, stays as it is.
//!
//! The D-Bus calls run on one worker thread, each with a short timeout, so a
//! player that does not answer cannot delay the hotkey or a stop.

use anyhow::{anyhow, Context, Result};
use async_trait::async_trait;
use std::future::Future;
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};
use tokio::sync::mpsc as async_mpsc;
use tokio::sync::Mutex;
use tracing::{debug, info, warn};
use zbus::connection::Builder;
use zbus::zvariant::{DynamicType, OwnedValue};
use zbus::{Address, Connection};

const PREFIX: &str = "org.mpris.MediaPlayer2.";
// playerctld sends each call on to the player that played last, so through
// it Hush would pause and resume that player twice.
const PROXY: &str = "org.mpris.MediaPlayer2.playerctld";
const OBJECT: &str = "/org/mpris/MediaPlayer2";
const PLAYER: &str = "org.mpris.MediaPlayer2.Player";
const PROPERTIES: &str = "org.freedesktop.DBus.Properties";

/// How long one D-Bus call can take.
pub const CALL_TIMEOUT: Duration = Duration::from_millis(500);
/// How long a shutdown waits for the worker to resume the players.
const SHUTDOWN_WAIT: Duration = Duration::from_secs(2);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Playback {
    Playing,
    Paused,
    Stopped,
}

impl Playback {
    fn parse(status: &str) -> Result<Self> {
        match status {
            "Playing" => Ok(Self::Playing),
            "Paused" => Ok(Self::Paused),
            "Stopped" => Ok(Self::Stopped),
            other => Err(anyhow!("unknown playback status '{}'", other)),
        }
    }
}

/// The media players that Hush can pause.
#[async_trait]
pub trait Players: Send + Sync {
    /// The bus names of the players.
    async fn names(&self) -> Result<Vec<String>>;
    async fn status(&self, name: &str) -> Result<Playback>;
    async fn pause(&self, name: &str) -> Result<()>;
    async fn play(&self, name: &str) -> Result<()>;
}

/// The bus name belongs to a player that Hush controls.
pub fn is_player(name: &str) -> bool {
    name.starts_with(PREFIX) && name != PROXY
}

/// Pause each player that plays. Returns the names of the players paused.
pub async fn pause_playing<P: Players + ?Sized>(players: &P) -> Vec<String> {
    let names = match players.names().await {
        Ok(names) => names,
        Err(e) => {
            warn!("Could not list the media players: {:#}", e);
            return Vec::new();
        },
    };
    let mut paused = Vec::new();
    for name in names {
        match players.status(&name).await {
            Ok(Playback::Playing) => match players.pause(&name).await {
                Ok(()) => {
                    debug!(player = %name, "Paused the media player");
                    paused.push(name);
                },
                Err(e) => debug!(player = %name, "Could not pause the media player: {:#}", e),
            },
            Ok(_) => {},
            Err(e) => debug!(player = %name, "Could not read the media player: {:#}", e),
        }
    }
    paused
}

/// Resume the players in `paused` that are still paused. A player that is
/// gone, or that plays or stopped, stays as it is.
pub async fn resume_paused<P: Players + ?Sized>(players: &P, paused: Vec<String>) {
    if paused.is_empty() {
        return;
    }
    let present = match players.names().await {
        Ok(names) => names,
        Err(e) => {
            warn!("Could not list the media players to resume them: {:#}", e);
            return;
        },
    };
    for name in paused {
        if !present.contains(&name) {
            debug!(player = %name, "The media player is gone");
            continue;
        }
        match players.status(&name).await {
            Ok(Playback::Paused) => match players.play(&name).await {
                Ok(()) => debug!(player = %name, "Resumed the media player"),
                Err(e) => debug!(player = %name, "Could not resume the media player: {:#}", e),
            },
            Ok(status) => debug!(player = %name, ?status, "The media player is not paused now"),
            Err(e) => debug!(player = %name, "Could not read the media player: {:#}", e),
        }
    }
}

/// The players on the session bus. The connection opens at the first call.
/// After it fails to open, or closes, the next call opens a new one.
#[derive(Default)]
pub struct SessionPlayers {
    /// The bus to use, if not the session bus.
    address: Option<Address>,
    connection: Mutex<Option<Connection>>,
}

impl SessionPlayers {
    async fn connection(&self) -> Result<Connection> {
        let mut current = self.connection.lock().await;
        if let Some(connection) = current.as_ref().filter(|open| !open.is_closed()) {
            return Ok(connection.clone());
        }
        let connection = within(self.open()).await?.map_err(flat)?;
        *current = Some(connection.clone());
        Ok(connection)
    }

    async fn open(&self) -> zbus::Result<Connection> {
        let builder = match &self.address {
            Some(address) => Builder::address(address.clone())?,
            None => Builder::session()?,
        };
        builder.build().await
    }

    /// Call a method. If the connection closes before the answer, the call
    /// runs once more on a new connection. Only methods that do no harm when
    /// they run twice can use it.
    async fn call<B>(
        &self,
        name: &str,
        path: &str,
        interface: &str,
        method: &str,
        body: &B,
    ) -> Result<zbus::Message>
    where
        B: serde::Serialize + DynamicType + Sync,
    {
        match self.call_once(name, path, interface, method, body).await {
            Err(error) if error.is::<Closed>() => {
                debug!("{}", error);
                self.call_once(name, path, interface, method, body).await
            },
            result => result,
        }
    }

    /// Call a method. The error is [`Closed`] when the connection closed
    /// before the answer, so the method can have run.
    async fn call_once<B>(
        &self,
        name: &str,
        path: &str,
        interface: &str,
        method: &str,
        body: &B,
    ) -> Result<zbus::Message>
    where
        B: serde::Serialize + DynamicType + Sync,
    {
        let connection = self.connection().await?;
        let call = connection.call_method(Some(name), path, Some(interface), method, body);
        match within(call).await? {
            Ok(reply) => Ok(reply),
            Err(error @ zbus::Error::MethodError(..)) => Err(flat(error)),
            Err(error) => {
                // A call can fail before `is_closed` tells it, so this
                // connection must not serve the next call.
                *self.connection.lock().await = None;
                Err(Closed(error.to_string()).into())
            },
        }
    }
}

#[derive(Debug, thiserror::Error)]
#[error("the connection to the session bus closed: {0}")]
struct Closed(String);

#[async_trait]
impl Players for SessionPlayers {
    async fn names(&self) -> Result<Vec<String>> {
        let reply = self
            .call(
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
                "ListNames",
                &(),
            )
            .await?;
        let names: Vec<String> = reply.body().deserialize()?;
        Ok(names.into_iter().filter(|name| is_player(name)).collect())
    }

    async fn status(&self, name: &str) -> Result<Playback> {
        let reply = self
            .call(name, OBJECT, PROPERTIES, "Get", &(PLAYER, "PlaybackStatus"))
            .await?;
        let value: OwnedValue = reply.body().deserialize()?;
        Playback::parse(&String::try_from(value)?)
    }

    async fn pause(&self, name: &str) -> Result<()> {
        self.call(name, OBJECT, PLAYER, "Pause", &())
            .await
            .map(drop)
    }

    async fn play(&self, name: &str) -> Result<()> {
        let play = || self.call_once(name, OBJECT, PLAYER, "Play", &());
        match play().await {
            // Play also starts a stopped player. The first call can have run,
            // and the user can have stopped the player since.
            Err(error) if error.is::<Closed>() => {
                debug!("{}", error);
                match self.status(name).await? {
                    Playback::Paused => play().await.map(drop),
                    Playback::Playing => Ok(()),
                    Playback::Stopped => Err(anyhow!("the player stopped")),
                }
            },
            result => result.map(drop),
        }
    }
}

async fn within<T>(call: impl Future<Output = T>) -> Result<T> {
    tokio::time::timeout(CALL_TIMEOUT, call)
        .await
        .map_err(|_| anyhow!("no answer in {} ms", CALL_TIMEOUT.as_millis()))
}

/// A zbus error already shows its source, which `{:#}` would repeat.
fn flat(error: zbus::Error) -> anyhow::Error {
    anyhow!("{}", error)
}

/// Connect to the session bus and count the media players on it.
pub async fn probe() -> Result<usize> {
    Ok(SessionPlayers::default().names().await?.len())
}

/// When a take pauses the players, and whether its end resumes them.
#[derive(Debug, Default)]
pub struct PauseTiming {
    not_before: Option<Instant>,
    due: Option<Instant>,
    paused: bool,
}

impl PauseTiming {
    /// A take started at `at`. With `tap_window`, the press can still turn
    /// out to be a tap, which discards the take, so the pause waits until
    /// the window closes.
    pub fn started(&mut self, at: Instant, tap_window: Option<Duration>) {
        self.not_before = Some(at + tap_window.unwrap_or_default());
        self.due = None;
    }

    /// The first audio frame of the take arrived at `at`.
    pub fn live(&mut self, at: Instant) {
        self.due = Some(self.not_before.map_or(at, |not_before| at.max(not_before)));
    }

    /// True once per take, when the players must pause.
    pub fn poll(&mut self, now: Instant) -> bool {
        match self.due {
            Some(due) if now >= due => {
                self.due = None;
                self.paused = true;
                true
            },
            _ => false,
        }
    }

    /// The take ended for any reason. True when the players must resume.
    pub fn ended(&mut self) -> bool {
        let paused = self.paused;
        *self = Self::default();
        paused
    }
}

enum Request {
    Pause,
    Resume,
}

struct Worker {
    requests: async_mpsc::UnboundedSender<Request>,
    /// Disconnects when the worker thread ends.
    done: mpsc::Receiver<()>,
}

/// Pauses the media players during each take. Without `audio.pause_media`,
/// it does nothing.
pub struct MediaPause {
    timing: PauseTiming,
    worker: Option<Worker>,
}

impl MediaPause {
    pub fn new(enabled: bool) -> Self {
        if !enabled {
            return Self::off();
        }
        match Self::with_players(SessionPlayers::default()) {
            Ok(media) => {
                info!("Media players pause while Hush records");
                media
            },
            Err(e) => {
                warn!("Media players will not pause: {:#}", e);
                Self::off()
            },
        }
    }

    fn off() -> Self {
        Self {
            timing: PauseTiming::default(),
            worker: None,
        }
    }

    pub fn with_players<P: Players + 'static>(players: P) -> Result<Self> {
        let (requests, request_rx) = async_mpsc::unbounded_channel();
        let (done_tx, done) = mpsc::channel::<()>();
        thread::Builder::new()
            .name("hush-media".into())
            .spawn(move || {
                let _done = done_tx;
                match tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime.block_on(serve(players, request_rx)),
                    Err(e) => warn!("Media players will not pause: {}", e),
                }
            })
            .context("Failed to start the media player thread")?;
        Ok(Self {
            timing: PauseTiming::default(),
            worker: Some(Worker { requests, done }),
        })
    }

    /// See [`PauseTiming::started`].
    pub fn started(&mut self, at: Instant, tap_window: Option<Duration>) {
        self.timing.started(at, tap_window);
    }

    pub fn live(&mut self, at: Instant) {
        self.timing.live(at);
    }

    pub fn poll(&mut self, now: Instant) {
        if self.timing.poll(now) {
            self.send(Request::Pause);
        }
    }

    /// Call it as soon as the capture stops, before transcription.
    pub fn ended(&mut self) {
        if self.timing.ended() {
            self.send(Request::Resume);
        }
    }

    fn send(&self, request: Request) {
        let Some(worker) = &self.worker else {
            return;
        };
        if worker.requests.send(request).is_err() {
            debug!("The media player thread has stopped");
        }
    }
}

impl Drop for MediaPause {
    fn drop(&mut self) {
        self.ended();
        if let Some(Worker { requests, done }) = self.worker.take() {
            drop(requests);
            let _ = done.recv_timeout(SHUTDOWN_WAIT);
        }
    }
}

async fn serve<P: Players>(players: P, mut requests: async_mpsc::UnboundedReceiver<Request>) {
    let mut paused: Vec<String> = Vec::new();
    while let Some(request) = requests.recv().await {
        match request {
            Request::Pause => {
                for name in pause_playing(&players).await {
                    if !paused.contains(&name) {
                        paused.push(name);
                    }
                }
            },
            Request::Resume => resume_paused(&players, std::mem::take(&mut paused)).await,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use parking_lot::Mutex;
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    const SPOTIFY: &str = "org.mpris.MediaPlayer2.spotify";
    const FIREFOX: &str = "org.mpris.MediaPlayer2.firefox.instance_1_42";
    const VLC: &str = "org.mpris.MediaPlayer2.vlc";
    const TAP: Duration = Duration::from_millis(300);

    #[derive(Default)]
    struct State {
        players: BTreeMap<String, Playback>,
        silent: BTreeSet<String>,
        calls: Vec<String>,
    }

    #[derive(Clone, Default)]
    struct Fake(Arc<Mutex<State>>);

    impl Fake {
        fn with(players: &[(&str, Playback)]) -> Self {
            let fake = Self::default();
            for (name, status) in players {
                fake.set(name, *status);
            }
            fake
        }

        fn set(&self, name: &str, status: Playback) {
            self.0.lock().players.insert(name.to_string(), status);
        }

        fn remove(&self, name: &str) {
            self.0.lock().players.remove(name);
        }

        fn silence(&self, name: &str) {
            self.0.lock().silent.insert(name.to_string());
        }

        fn status_of(&self, name: &str) -> Option<Playback> {
            self.0.lock().players.get(name).copied()
        }

        fn calls(&self) -> Vec<String> {
            self.0.lock().calls.clone()
        }

        fn command(&self, verb: &str, name: &str, next: Playback) -> Result<()> {
            let mut state = self.0.lock();
            state.calls.push(format!("{} {}", verb, name));
            if state.silent.contains(name) {
                return Err(anyhow!("no answer"));
            }
            match state.players.get_mut(name) {
                Some(status) => {
                    *status = next;
                    Ok(())
                },
                None => Err(anyhow!("no such name")),
            }
        }
    }

    #[async_trait]
    impl Players for Fake {
        async fn names(&self) -> Result<Vec<String>> {
            Ok(self.0.lock().players.keys().cloned().collect())
        }

        async fn status(&self, name: &str) -> Result<Playback> {
            let state = self.0.lock();
            if state.silent.contains(name) {
                return Err(anyhow!("no answer"));
            }
            state
                .players
                .get(name)
                .copied()
                .ok_or_else(|| anyhow!("no such name"))
        }

        async fn pause(&self, name: &str) -> Result<()> {
            self.command("pause", name, Playback::Paused)
        }

        async fn play(&self, name: &str) -> Result<()> {
            self.command("play", name, Playback::Playing)
        }
    }

    #[derive(Default)]
    struct BusState {
        status: String,
        opened: usize,
        /// The next command gets no answer, because the connection closes. It
        /// leaves the player at this status.
        lost_answer: Option<&'static str>,
        connections: Vec<Connection>,
    }

    /// A bus with one player on it, at a socket of its own.
    struct FakeBus {
        address: Address,
        state: Arc<Mutex<BusState>>,
        _dir: tempfile::TempDir,
    }

    impl FakeBus {
        fn with_a_player_that_plays() -> Self {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join("bus");
            let listener = tokio::net::UnixListener::bind(&path).unwrap();
            let state = Arc::new(Mutex::new(BusState {
                status: "Playing".to_string(),
                ..BusState::default()
            }));
            tokio::spawn({
                let state = state.clone();
                async move {
                    while let Ok((stream, _)) = listener.accept().await {
                        let connection = Builder::unix_stream(stream)
                            .server(zbus::Guid::generate())
                            .unwrap()
                            .p2p()
                            .serve_at("/org/freedesktop/DBus", BusObject)
                            .unwrap()
                            .serve_at(OBJECT, PlayerObject(state.clone()))
                            .unwrap()
                            .build()
                            .await
                            .unwrap();
                        let mut state = state.lock();
                        state.opened += 1;
                        state.connections.push(connection);
                    }
                }
            });
            Self {
                address: format!("unix:path={}", path.display())
                    .as_str()
                    .try_into()
                    .unwrap(),
                state,
                _dir: dir,
            }
        }

        fn players(&self) -> SessionPlayers {
            SessionPlayers {
                address: Some(self.address.clone()),
                ..SessionPlayers::default()
            }
        }

        async fn close_connections(&self) {
            let connections = std::mem::take(&mut self.state.lock().connections);
            for connection in connections {
                connection.close().await.unwrap();
            }
        }

        fn status(&self) -> String {
            self.state.lock().status.clone()
        }

        fn opened(&self) -> usize {
            self.state.lock().opened
        }
    }

    struct BusObject;

    #[zbus::interface(name = "org.freedesktop.DBus")]
    impl BusObject {
        fn hello(&self) -> &str {
            ":1.1"
        }

        fn list_names(&self) -> Vec<&str> {
            vec![VLC]
        }
    }

    struct PlayerObject(Arc<Mutex<BusState>>);

    impl PlayerObject {
        async fn enter(&self, status: &str, connection: &Connection) {
            let lost_answer = {
                let mut state = self.0.lock();
                let lost_answer = state.lost_answer.take();
                state.status = lost_answer.unwrap_or(status).to_string();
                lost_answer
            };
            if lost_answer.is_some() {
                connection.clone().close().await.unwrap();
            }
        }
    }

    #[zbus::interface(name = "org.mpris.MediaPlayer2.Player")]
    impl PlayerObject {
        #[zbus(property)]
        fn playback_status(&self) -> String {
            self.0.lock().status.clone()
        }

        async fn pause(&self, #[zbus(connection)] connection: &Connection) {
            self.enter("Paused", connection).await;
        }

        async fn play(&self, #[zbus(connection)] connection: &Connection) {
            self.enter("Playing", connection).await;
        }
    }

    #[tokio::test]
    async fn takes_share_one_connection_while_it_is_open() {
        let bus = FakeBus::with_a_player_that_plays();
        let players = bus.players();
        for _ in 0..2 {
            let paused = pause_playing(&players).await;
            assert_eq!(bus.status(), "Paused");
            resume_paused(&players, paused).await;
            assert_eq!(bus.status(), "Playing");
        }
        assert_eq!(bus.opened(), 1);
    }

    #[tokio::test]
    async fn the_next_take_opens_a_new_connection_when_the_last_one_closed() {
        let bus = FakeBus::with_a_player_that_plays();
        let players = bus.players();
        let paused = pause_playing(&players).await;
        resume_paused(&players, paused).await;
        bus.close_connections().await;

        let paused = pause_playing(&players).await;
        assert_eq!(paused, vec![VLC.to_string()]);
        assert_eq!(bus.status(), "Paused");
        assert_eq!(bus.opened(), 2);
    }

    #[tokio::test]
    async fn players_resume_when_the_connection_closes_during_the_take() {
        let bus = FakeBus::with_a_player_that_plays();
        let players = bus.players();
        let paused = pause_playing(&players).await;
        assert_eq!(bus.status(), "Paused");
        bus.close_connections().await;

        resume_paused(&players, paused).await;
        assert_eq!(bus.status(), "Playing");
        assert_eq!(bus.opened(), 2);
    }

    #[tokio::test]
    async fn a_player_resumes_when_the_connection_closes_before_its_answer() {
        let bus = FakeBus::with_a_player_that_plays();
        let players = bus.players();
        bus.state.lock().lost_answer = Some("Paused");
        let paused = pause_playing(&players).await;
        assert_eq!(paused, vec![VLC.to_string()]);
        assert_eq!(bus.status(), "Paused");

        resume_paused(&players, paused).await;
        assert_eq!(bus.status(), "Playing");
        assert_eq!(bus.opened(), 2);
    }

    #[tokio::test]
    async fn a_player_resumes_when_the_connection_closes_before_it_plays() {
        let bus = FakeBus::with_a_player_that_plays();
        let players = bus.players();
        let paused = pause_playing(&players).await;
        bus.state.lock().lost_answer = Some("Paused");

        resume_paused(&players, paused).await;
        assert_eq!(bus.status(), "Playing");
        assert_eq!(bus.opened(), 2);
    }

    #[tokio::test]
    async fn a_player_stopped_after_a_lost_answer_stays_stopped() {
        let bus = FakeBus::with_a_player_that_plays();
        let players = bus.players();
        let paused = pause_playing(&players).await;
        bus.state.lock().lost_answer = Some("Stopped");

        resume_paused(&players, paused).await;
        assert_eq!(bus.status(), "Stopped");
        assert_eq!(bus.opened(), 2);
    }

    fn at(base: Instant, ms: u64) -> Instant {
        base + Duration::from_millis(ms)
    }

    #[tokio::test]
    async fn only_players_that_play_pause() {
        let fake = Fake::with(&[
            (SPOTIFY, Playback::Playing),
            (FIREFOX, Playback::Paused),
            (VLC, Playback::Stopped),
        ]);
        assert_eq!(pause_playing(&fake).await, vec![SPOTIFY.to_string()]);
        assert_eq!(fake.calls(), vec![format!("pause {}", SPOTIFY)]);
        assert_eq!(fake.status_of(SPOTIFY), Some(Playback::Paused));
        assert_eq!(fake.status_of(VLC), Some(Playback::Stopped));
    }

    #[tokio::test]
    async fn only_players_that_are_still_paused_resume() {
        let fake = Fake::with(&[(SPOTIFY, Playback::Playing), (VLC, Playback::Playing)]);
        let paused = pause_playing(&fake).await;
        assert_eq!(paused.len(), 2);
        fake.set(VLC, Playback::Stopped);

        resume_paused(&fake, paused).await;
        assert_eq!(fake.status_of(SPOTIFY), Some(Playback::Playing));
        assert_eq!(fake.status_of(VLC), Some(Playback::Stopped));
        assert!(!fake.calls().contains(&format!("play {}", VLC)));
    }

    #[tokio::test]
    async fn a_player_paused_before_the_take_stays_paused() {
        let fake = Fake::with(&[(SPOTIFY, Playback::Playing), (FIREFOX, Playback::Paused)]);
        let paused = pause_playing(&fake).await;
        resume_paused(&fake, paused).await;
        assert_eq!(fake.status_of(FIREFOX), Some(Playback::Paused));
        assert_eq!(
            fake.calls(),
            vec![format!("pause {}", SPOTIFY), format!("play {}", SPOTIFY)]
        );
    }

    #[tokio::test]
    async fn a_player_that_is_gone_is_skipped() {
        let fake = Fake::with(&[(FIREFOX, Playback::Playing), (VLC, Playback::Playing)]);
        let paused = pause_playing(&fake).await;
        fake.remove(FIREFOX);

        resume_paused(&fake, paused).await;
        assert!(!fake.calls().contains(&format!("play {}", FIREFOX)));
        assert_eq!(fake.status_of(VLC), Some(Playback::Playing));
    }

    #[tokio::test]
    async fn a_player_that_does_not_answer_does_not_stop_the_others() {
        let fake = Fake::with(&[(SPOTIFY, Playback::Playing), (VLC, Playback::Playing)]);
        fake.silence(SPOTIFY);
        let paused = pause_playing(&fake).await;
        assert_eq!(paused, vec![VLC.to_string()]);

        resume_paused(&fake, paused).await;
        assert_eq!(fake.status_of(VLC), Some(Playback::Playing));
    }

    #[test]
    fn a_tap_pauses_nothing() {
        let fake = Fake::with(&[(SPOTIFY, Playback::Playing)]);
        let base = Instant::now();
        let mut media = MediaPause::with_players(fake.clone()).unwrap();
        media.started(base, Some(TAP));
        media.live(at(base, 5));
        media.poll(at(base, 16));
        media.poll(at(base, 120));
        media.ended();
        drop(media);

        assert!(fake.calls().is_empty());
        assert_eq!(fake.status_of(SPOTIFY), Some(Playback::Playing));
    }

    #[test]
    fn a_hold_pauses_when_the_tap_window_closes_and_resumes_at_the_end() {
        let fake = Fake::with(&[(SPOTIFY, Playback::Playing)]);
        let base = Instant::now();
        let mut media = MediaPause::with_players(fake.clone()).unwrap();
        media.started(base, Some(TAP));
        media.live(at(base, 5));
        media.poll(at(base, 299));
        media.poll(at(base, 300));
        media.poll(at(base, 316));
        media.ended();
        drop(media);

        assert_eq!(
            fake.calls(),
            vec![format!("pause {}", SPOTIFY), format!("play {}", SPOTIFY)]
        );
        assert_eq!(fake.status_of(SPOTIFY), Some(Playback::Playing));
    }

    #[test]
    fn a_shutdown_during_a_take_resumes_the_players() {
        let fake = Fake::with(&[(SPOTIFY, Playback::Playing)]);
        let base = Instant::now();
        let mut media = MediaPause::with_players(fake.clone()).unwrap();
        media.started(base, None);
        media.live(at(base, 5));
        media.poll(at(base, 16));
        drop(media);

        assert_eq!(fake.status_of(SPOTIFY), Some(Playback::Playing));
        assert_eq!(fake.calls().len(), 2);
    }

    #[test]
    fn a_take_without_a_tap_window_pauses_at_its_first_frame() {
        let base = Instant::now();
        let mut timing = PauseTiming::default();
        timing.started(base, None);
        assert!(
            !timing.poll(at(base, 600)),
            "no pause before the first frame"
        );
        timing.live(at(base, 650));
        assert!(timing.poll(at(base, 650)));
        assert!(!timing.poll(at(base, 700)), "the pause goes out once");
        assert!(timing.ended());
        assert!(!timing.ended(), "the resume goes out once");
    }

    #[test]
    fn a_slow_first_frame_pauses_when_it_arrives() {
        let base = Instant::now();
        let mut timing = PauseTiming::default();
        timing.started(base, Some(TAP));
        timing.live(at(base, 900));
        assert!(timing.poll(at(base, 900)));
    }

    #[test]
    fn a_take_that_never_goes_live_resumes_nothing() {
        let base = Instant::now();
        let mut timing = PauseTiming::default();
        timing.started(base, None);
        assert!(!timing.poll(at(base, 5000)));
        assert!(!timing.ended());
    }

    #[test]
    fn only_mpris_players_count() {
        assert!(is_player(SPOTIFY));
        assert!(is_player(FIREFOX));
        assert!(!is_player("org.mpris.MediaPlayer2.playerctld"));
        assert!(!is_player("org.freedesktop.Notifications"));
        assert!(!is_player(":1.42"));
    }

    #[test]
    fn playback_status_parses() {
        assert_eq!(Playback::parse("Playing").unwrap(), Playback::Playing);
        assert_eq!(Playback::parse("Paused").unwrap(), Playback::Paused);
        assert_eq!(Playback::parse("Stopped").unwrap(), Playback::Stopped);
        assert!(Playback::parse("Buffering").is_err());
    }
}
