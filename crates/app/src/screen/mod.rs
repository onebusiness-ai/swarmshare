//! Screen sharing with one contact at a time.
//!
//! The picture only ever travels over a direct connection. The relay carries the invitation
//! and helps the devices find each other; whenever the direct connection is gone, unsent
//! picture data is thrown away and nothing more is sent until it is back.

mod control;
#[cfg_attr(not(feature = "screen"), path = "novideo.rs")]
mod video;

use std::{
    sync::{Arc, Mutex, atomic::Ordering},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use iroh::{
    Endpoint, EndpointAddr, EndpointId,
    endpoint::{Connection, RecvStream, SendStream},
    protocol::{AcceptError, ProtocolHandler},
};
use serde::de::DeserializeOwned;
pub use swarmshare_proto::screen::{ALPN, Input};
use swarmshare_proto::screen::{EndReason, FrameHeader, MAX_MESSAGE, ToSharer, ToViewer};
use tokio::sync::{mpsc, watch};
use tracing::{debug, warn};

use self::control::Control;
pub use self::video::{Picture, can_share};
use crate::{coordinator::Gate, net, send::CLOSE_NOT_A_CONTACT};

const CONNECT_WITHIN: Duration = Duration::from_secs(20);
/// How long the viewer has to answer an invitation.
const ANSWER_WITHIN: Duration = Duration::from_secs(90);
const DIRECT_WITHIN: Duration = Duration::from_secs(30);
/// Frames sent but not yet acknowledged; more would only add delay.
const MAX_IN_FLIGHT: u64 = 4;
/// After a "no", ignore further requests for control this long.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(10);

/// What the user sees.
#[derive(Debug, Clone, Default)]
pub enum View {
    #[default]
    Idle,
    /// Waiting for the contact to answer.
    Inviting(EndpointId),
    /// A contact wants to show their screen.
    Invited(EndpointId),
    Sharing {
        peer: EndpointId,
        paused: bool,
        control: ControlState,
    },
    Watching {
        peer: EndpointId,
        paused: bool,
        control: ControlState,
        /// The newest picture and its number.
        picture: Option<(u64, Arc<Picture>)>,
    },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum ControlState {
    #[default]
    None,
    Requested,
    Granted,
}

/// What the user does.
#[derive(Debug)]
pub enum Action {
    /// Answer an invitation.
    Answer(bool),
    /// End the session, whichever side this is.
    Stop,
    /// Sharing: give control, or say no, or take it back.
    AllowControl(bool),
    /// Watching: ask for control, or give it back.
    WantControl(bool),
    Input(Input),
}

type Notify = dyn Fn(String, bool) + Send + Sync;

/// The screen sharing service. Cheap to clone.
#[derive(Clone)]
pub struct Screen(Arc<Inner>);

struct Inner {
    gate: Gate,
    state: Mutex<State>,
    repaint: Arc<dyn Fn() + Send + Sync>,
    notify: Box<Notify>,
}

#[derive(Default)]
struct State {
    view: View,
    actions: Option<mpsc::UnboundedSender<Action>>,
}

impl std::fmt::Debug for Screen {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Screen")
    }
}

/// The one running session; frees the place when dropped.
struct Session {
    screen: Screen,
    actions: mpsc::UnboundedReceiver<Action>,
}

impl Drop for Session {
    fn drop(&mut self) {
        *self.screen.0.state.lock().expect("poisoned") = State::default();
        (self.screen.0.repaint)();
    }
}

impl Session {
    fn show(&self, change: impl FnOnce(&mut View)) {
        change(&mut self.screen.0.state.lock().expect("poisoned").view);
        (self.screen.0.repaint)();
    }

    fn show_paused(&self, now: bool) {
        self.show(|v| {
            if let View::Sharing { paused, .. } | View::Watching { paused, .. } = v {
                *paused = now;
            }
        });
    }

    fn show_control(&self, now: ControlState) {
        self.show(|v| {
            if let View::Sharing { control, .. } | View::Watching { control, .. } = v {
                *control = now;
            }
        });
    }
}

impl Screen {
    pub fn new(
        gate: Gate,
        repaint: Arc<dyn Fn() + Send + Sync>,
        notify: impl Fn(String, bool) + Send + Sync + 'static,
    ) -> Self {
        Self(Arc::new(Inner {
            gate,
            state: Mutex::default(),
            repaint,
            notify: Box::new(notify),
        }))
    }

    pub fn view(&self) -> View {
        self.0.state.lock().expect("poisoned").view.clone()
    }

    pub fn act(&self, action: Action) {
        if let Some(tx) = &self.0.state.lock().expect("poisoned").actions {
            let _ = tx.send(action);
        }
    }

    fn claim(&self, view: View) -> Option<Session> {
        let mut state = self.0.state.lock().expect("poisoned");
        if state.actions.is_some() {
            return None;
        }
        let (tx, actions) = mpsc::unbounded_channel();
        *state = State {
            view,
            actions: Some(tx),
        };
        drop(state);
        (self.0.repaint)();
        Some(Session {
            screen: self.clone(),
            actions,
        })
    }

    // ---------- sharing ----------

    /// Invites a contact to watch this screen, and shares it until either side stops.
    pub async fn share(&self, endpoint: Endpoint, to: EndpointAddr) {
        let peer = to.id;
        let Some(mut session) = self.claim(View::Inviting(peer)) else {
            (self.0.notify)(
                "Screen sharing is already in use. Stop it first.".into(),
                true,
            );
            return;
        };
        if !video::allowed() {
            (self.0.notify)(
                "Allow SwarmShare in System Settings > Privacy & Security > Screen Recording, \
                 then restart SwarmShare."
                    .into(),
                true,
            );
            return;
        }
        let result = async {
            let conn = tokio::select! {
                r = tokio::time::timeout(CONNECT_WITHIN, endpoint.connect(to, ALPN)) => r
                    .map_err(anyhow::Error::from)
                    .and_then(|r| Ok(r?))
                    .inspect_err(|e| warn!("connecting to share the screen failed: {e:#}"))
                    .ok()
                    .context("they're offline, or their SwarmShare is too old for this")?,
                () = stopped(&mut session.actions) => return Ok(None),
            };
            let result = self.share_over(&conn, &mut session, start_capture).await;
            conn.close(0u32.into(), b"done");
            result
        }
        .await;
        drop(session);
        match result {
            Ok(None) => {}
            Ok(Some(text)) => (self.0.notify)(text, false),
            Err(e) => (self.0.notify)(format!("Screen sharing ended: {e:#}."), true),
        }
    }

    /// Returns what to tell the user, if anything.
    async fn share_over(
        &self,
        conn: &Connection,
        session: &mut Session,
        capture: impl FnOnce() -> Capture,
    ) -> Result<Option<String>> {
        let peer = conn.remote_id();
        let (mut send, recv) = conn.open_bi().await?;
        net::write_frame(&mut send, &ToViewer::Invite).await?;
        let mut messages = read_messages::<ToSharer>(recv);

        let answer = async {
            loop {
                tokio::select! {
                    m = messages.recv() => return m.map(Some),
                    a = session.actions.recv() => if matches!(a, Some(Action::Stop) | None) {
                        return Some(None);
                    },
                }
            }
        };
        match tokio::time::timeout(ANSWER_WITHIN, answer).await {
            Err(_) => {
                let _ = net::write_frame(&mut send, &ToViewer::End(EndReason::Stopped)).await;
                return Ok(Some("No answer to your screen sharing invitation.".into()));
            }
            Ok(Some(None)) => {
                end(conn, &mut send, EndReason::Stopped).await;
                return Ok(None);
            }
            Ok(Some(Some(ToSharer::Accept))) => {}
            Ok(Some(Some(ToSharer::Decline { busy }))) => {
                return Ok(Some(
                    if busy {
                        "They're busy with another screen, or can't show one."
                    } else {
                        "Your screen sharing invitation was declined."
                    }
                    .into(),
                ));
            }
            Ok(Some(Some(_))) => bail!("unexpected answer"),
            Ok(None) => bail!("the connection was lost"),
        }

        // From here on, only directly.
        let mut direct = watch_direct(conn);
        session.show(|v| {
            *v = View::Sharing {
                peer,
                paused: true,
                control: ControlState::None,
            }
        });
        let connected = tokio::select! {
            r = tokio::time::timeout(DIRECT_WITHIN, until(&mut direct, true)) =>
                matches!(r, Ok(true)),
            () = stopped(&mut session.actions) => {
                end(conn, &mut send, EndReason::Stopped).await;
                return Ok(None);
            }
            _ = conn.closed() => return Ok(Some("They stopped watching.".into())),
        };
        if !connected {
            for p in conn.paths().iter() {
                warn!(
                    selected = p.is_selected(),
                    addr = ?p.remote_addr(),
                    rtt = ?p.rtt(),
                    "no direct connection"
                );
            }
            end(conn, &mut send, EndReason::NoDirectConnection).await;
            bail!("a direct connection between your devices isn't possible");
        }

        let result = self
            .stream(conn, &mut send, &mut messages, session, direct, capture())
            .await;
        let reason = match &result {
            Ok(_) => EndReason::Stopped,
            Err(_) => EndReason::Failed,
        };
        end(conn, &mut send, reason).await;
        result
    }

    async fn stream(
        &self,
        conn: &Connection,
        send: &mut SendStream,
        messages: &mut mpsc::Receiver<ToSharer>,
        session: &mut Session,
        mut direct: watch::Receiver<bool>,
        mut capture: Capture,
    ) -> Result<Option<String>> {
        let peer = conn.remote_id();
        let mut control: Option<Control> = None;
        let mut asking = false;
        let mut refused: Option<Instant> = None;
        let mut video: Option<SendStream> = None;
        let (mut sent, mut acked) = (0u64, 0u64);
        let mut paused: Option<bool> = None;
        let mut check = tokio::time::interval(Duration::from_secs(1));
        let (control_tx, mut control_rx) = mpsc::channel::<Result<Control>>(1);

        loop {
            let up = *direct.borrow_and_update();
            if paused != Some(!up) {
                paused = Some(!up);
                if !up {
                    // Nothing already queued may leave through the relay.
                    if let Some(mut v) = video.take() {
                        let _ = v.reset(0u32.into());
                    }
                    acked = sent;
                }
                session.show_paused(!up);
                net::write_frame(send, &ToViewer::Paused(!up)).await?;
            }
            if video.is_none() {
                capture.switches.key.store(true, Ordering::Relaxed);
            }
            let ready = up && sent - acked < MAX_IN_FLIGHT;
            capture.switches.hold.store(!ready, Ordering::Relaxed);

            tokio::select! {
                changed = direct.changed() => {
                    if changed.is_err() {
                        return Ok(Some("They stopped watching.".into()));
                    }
                }
                _ = check.tick() => {
                    if !self.0.gate.allows(&peer) {
                        conn.close(CLOSE_NOT_A_CONTACT.into(), b"not a contact");
                        return Ok(None);
                    }
                }
                action = session.actions.recv() => match action {
                    None | Some(Action::Stop) => return Ok(None),
                    Some(Action::AllowControl(true)) if asking => {
                        asking = false;
                        let tx = control_tx.clone();
                        tokio::task::spawn_blocking(move || {
                            let _ = tx.blocking_send(Control::start());
                        });
                    }
                    Some(Action::AllowControl(false)) => {
                        if std::mem::take(&mut asking) {
                            refused = Some(Instant::now());
                        }
                        control = None;
                        session.show_control(ControlState::None);
                        net::write_frame(send, &ToViewer::Control(false)).await?;
                    }
                    _ => {}
                },
                Some(result) = control_rx.recv() => {
                    let granted = result.is_ok();
                    match result {
                        Ok(c) => control = Some(c),
                        Err(e) => (self.0.notify)(format!("Can't give control: {e:#}"), true),
                    }
                    session.show_control(if granted {
                        ControlState::Granted
                    } else {
                        ControlState::None
                    });
                    net::write_frame(send, &ToViewer::Control(granted)).await?;
                }
                message = messages.recv() => match message {
                    None => return Ok(Some("They stopped watching.".into())),
                    Some(ToSharer::Ack(n)) => acked = acked.max(n.min(sent)),
                    Some(ToSharer::RequestControl) => {
                        let recently = refused.is_some_and(|t| t.elapsed() < ASK_AGAIN_AFTER);
                        if recently {
                            net::write_frame(send, &ToViewer::Control(false)).await?;
                        } else if control.is_none() && !asking {
                            asking = true;
                            session.show_control(ControlState::Requested);
                        }
                    }
                    Some(ToSharer::ReleaseControl) => {
                        asking = false;
                        control = None;
                        session.show_control(ControlState::None);
                    }
                    Some(ToSharer::Input(input)) => {
                        if up && let Some(c) = &control {
                            match input.validate() {
                                Ok(()) => c.perform(input),
                                Err(e) => warn!("ignored input: {e:#}"),
                            }
                        }
                    }
                    Some(ToSharer::Accept | ToSharer::Decline { .. }) => {}
                },
                frame = capture.frames.recv(), if ready => {
                    let frame = frame.context("the screen recording stopped")??;
                    if video.is_none() && !frame.key {
                        continue; // a key frame is on its way
                    }
                    let number = sent + 1;
                    let len = u32::try_from(frame.data.len())?;
                    let write = async {
                        if video.is_none() {
                            video = Some(conn.open_uni().await?);
                        }
                        let v = video.as_mut().expect("just opened");
                        v.write_all(&FrameHeader { number, len }.encode()).await?;
                        v.write_all(&frame.data).await?;
                        anyhow::Ok(())
                    };
                    let written = tokio::select! {
                        biased;
                        _ = until(&mut direct, false) => false,
                        r = write => {
                            r?;
                            true
                        }
                    };
                    if written {
                        sent = number;
                    } else if let Some(mut v) = video.take() {
                        // A partly written frame: start over, even if it's already back.
                        let _ = v.reset(0u32.into());
                    }
                }
            }
        }
    }

    // ---------- watching ----------

    async fn watch(&self, conn: Connection) -> Result<()> {
        let peer = conn.remote_id();
        if !self.0.gate.allows(&peer) {
            warn!(peer = %peer.fmt_short(), "rejected screen: not a mutual contact");
            conn.close(CLOSE_NOT_A_CONTACT.into(), b"not a contact");
            return Ok(());
        }
        let (mut send, mut recv) = conn.accept_bi().await?;
        let first: ToViewer =
            tokio::time::timeout(CONNECT_WITHIN, net::read_frame(&mut recv, MAX_MESSAGE))
                .await
                .context("no invitation")??;
        if first != ToViewer::Invite {
            bail!("unexpected first message");
        }
        let decoder = video::Decoder::new();
        let session = match &decoder {
            Ok(_) => self.claim(View::Invited(peer)),
            Err(_) => None,
        };
        let (Some(mut session), Ok(decoder)) = (session, decoder) else {
            net::write_frame(&mut send, &ToSharer::Decline { busy: true }).await?;
            let _ = send.finish();
            let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
            return Ok(());
        };
        let mut messages = read_messages::<ToViewer>(recv);

        let answer = async {
            loop {
                tokio::select! {
                    // Anything from the sharer at this point means they gave up.
                    _ = messages.recv() => return None,
                    a = session.actions.recv() => match a {
                        Some(Action::Answer(yes)) => return Some(yes),
                        Some(Action::Stop) | None => return Some(false),
                        _ => {}
                    },
                }
            }
        };
        match tokio::time::timeout(ANSWER_WITHIN, answer).await {
            Ok(Some(true)) => {}
            Ok(Some(false)) => {
                net::write_frame(&mut send, &ToSharer::Decline { busy: false }).await?;
                let _ = send.finish();
                let _ = tokio::time::timeout(Duration::from_secs(2), conn.closed()).await;
                return Ok(());
            }
            Ok(None) | Err(_) => return Ok(()),
        }
        session.show(|v| {
            *v = View::Watching {
                peer,
                paused: true,
                control: ControlState::None,
                picture: None,
            }
        });
        net::write_frame(&mut send, &ToSharer::Accept).await?;

        let text = self
            .show_screen(&conn, &mut send, &mut messages, &mut session, decoder)
            .await;
        conn.close(0u32.into(), b"done");
        drop(session);
        match text {
            Ok(None) => {}
            Ok(Some(text)) => (self.0.notify)(text, false),
            Err(e) => (self.0.notify)(format!("The shared screen closed: {e:#}."), true),
        }
        Ok(())
    }

    async fn show_screen(
        &self,
        conn: &Connection,
        send: &mut SendStream,
        messages: &mut mpsc::Receiver<ToViewer>,
        session: &mut Session,
        decoder: video::Decoder,
    ) -> Result<Option<String>> {
        let mut acks = self.receive_pictures(conn, decoder);
        let mut granted = false;
        loop {
            tokio::select! {
                message = messages.recv() => match message {
                    None => return Ok(Some("The shared screen closed: connection lost.".into())),
                    Some(ToViewer::Invite) => bail!("unexpected message"),
                    Some(ToViewer::Control(yes)) => {
                        granted = yes;
                        session.show_control(if yes {
                            ControlState::Granted
                        } else {
                            ControlState::None
                        });
                    }
                    Some(ToViewer::Paused(p)) => session.show_paused(p),
                    Some(ToViewer::End(reason)) => return Ok(Some(match reason {
                        EndReason::Stopped => "Screen sharing has ended.".into(),
                        EndReason::NoDirectConnection => "Screen sharing isn't possible: \
                            your devices can't connect directly.".into(),
                        EndReason::Failed => "Screen sharing stopped because of a problem on \
                            their side.".into(),
                    })),
                },
                Some(n) = acks.recv() => {
                    net::write_frame(send, &ToSharer::Ack(n)).await?;
                }
                action = session.actions.recv() => match action {
                    None | Some(Action::Stop) => return Ok(None),
                    Some(Action::WantControl(true)) => {
                        session.show_control(ControlState::Requested);
                        net::write_frame(send, &ToSharer::RequestControl).await?;
                    }
                    Some(Action::WantControl(false)) => {
                        granted = false;
                        session.show_control(ControlState::None);
                        net::write_frame(send, &ToSharer::ReleaseControl).await?;
                    }
                    Some(Action::Input(input)) if granted => {
                        net::write_frame(send, &ToSharer::Input(input)).await?;
                    }
                    _ => {}
                },
            }
        }
    }

    /// Reads, decodes and shows pictures until the connection closes. Returns the numbers of
    /// the frames that were handled.
    fn receive_pictures(
        &self,
        conn: &Connection,
        mut decoder: video::Decoder,
    ) -> mpsc::UnboundedReceiver<u64> {
        // `None` starts a new stream, which the decoder must know about.
        let (frame_tx, mut frames) = mpsc::channel::<Option<(u64, Vec<u8>)>>(2);
        let (ack_tx, acks) = mpsc::unbounded_channel();
        let conn = conn.clone();
        tokio::spawn(async move {
            while let Ok(mut stream) = conn.accept_uni().await {
                if frame_tx.send(None).await.is_err() {
                    return;
                }
                loop {
                    match read_picture(&mut stream).await {
                        Ok(frame) => {
                            if frame_tx.send(Some(frame)).await.is_err() {
                                return;
                            }
                        }
                        // The sharer drops a stream when the direct connection is gone.
                        Err(e) => {
                            debug!("picture stream ended: {e:#}");
                            break;
                        }
                    }
                }
            }
        });
        let this = self.clone();
        std::thread::spawn(move || {
            while let Some(frame) = frames.blocking_recv() {
                let Some((number, data)) = frame else {
                    match video::Decoder::new() {
                        Ok(d) => decoder = d,
                        Err(e) => {
                            warn!("no decoder: {e:#}");
                            return;
                        }
                    }
                    continue;
                };
                match decoder.decode(&data) {
                    Ok(Some(p)) => {
                        if let View::Watching { picture, .. } =
                            &mut this.0.state.lock().expect("poisoned").view
                        {
                            *picture = Some((number, Arc::new(p)));
                        }
                        (this.0.repaint)();
                    }
                    Ok(None) => {}
                    Err(e) => debug!("frame {number} can't be shown: {e:#}"),
                }
                if ack_tx.send(number).is_err() {
                    return;
                }
            }
        });
        acks
    }
}

impl ProtocolHandler for Screen {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        self.watch(connection).await.map_err(|e| {
            debug!("screen session: {e:#}");
            AcceptError::from_err(std::io::Error::other(e))
        })
    }
}

struct Capture {
    frames: mpsc::Receiver<Result<video::Encoded>>,
    switches: Arc<video::Switches>,
}

impl Drop for Capture {
    fn drop(&mut self) {
        self.switches.stop.store(true, Ordering::Relaxed);
    }
}

fn start_capture() -> Capture {
    let (tx, frames) = mpsc::channel(1);
    let switches = Arc::new(video::Switches::default());
    video::start(tx, switches.clone());
    Capture { frames, switches }
}

async fn stopped(actions: &mut mpsc::UnboundedReceiver<Action>) {
    while let Some(a) = actions.recv().await {
        if matches!(a, Action::Stop) {
            break;
        }
    }
}

/// Says why, and gives the message a moment to arrive.
async fn end(conn: &Connection, send: &mut SendStream, reason: EndReason) {
    if net::write_frame(send, &ToViewer::End(reason)).await.is_ok() {
        let _ = send.finish();
        let _ = tokio::time::timeout(Duration::from_secs(1), conn.closed()).await;
    }
}

async fn read_picture(stream: &mut RecvStream) -> Result<(u64, Vec<u8>)> {
    let mut header = [0; FrameHeader::SIZE];
    stream.read_exact(&mut header).await?;
    let header = FrameHeader::decode(&header)?;
    let mut data = vec![0; header.len as usize];
    stream.read_exact(&mut data).await?;
    Ok((header.number, data))
}

/// Reads messages on their own task: reading one isn't safe to cancel halfway.
fn read_messages<T: DeserializeOwned + Send + 'static>(mut recv: RecvStream) -> mpsc::Receiver<T> {
    let (tx, rx) = mpsc::channel(64);
    tokio::spawn(async move {
        while let Ok(m) = net::read_frame(&mut recv, MAX_MESSAGE).await {
            if tx.send(m).await.is_err() {
                break;
            }
        }
    });
    rx
}

/// Waits until `value` becomes `want`; false if it never will.
async fn until(value: &mut watch::Receiver<bool>, want: bool) -> bool {
    value.wait_for(|v| *v == want).await.is_ok()
}

/// Follows whether data goes directly to the other device. Ends with the connection.
fn watch_direct(conn: &Connection) -> watch::Receiver<bool> {
    let (tx, rx) = watch::channel(false);
    let conn = conn.clone();
    tokio::spawn(async move {
        let mut paths = conn.paths_stream();
        loop {
            let up = paths.wait_any(|p| p.is_selected() && p.is_ip()).await;
            if up.is_none() || tx.send(true).is_err() {
                return;
            }
            let down = paths.wait_none(|p| p.is_selected() && p.is_ip()).await;
            if down.is_none() || tx.send(false).is_err() {
                return;
            }
        }
    });
    rx
}

#[cfg(all(test, feature = "screen"))]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use iroh::protocol::Router;
    use swarmshare_proto::screen::{Key, Modifiers};

    use super::*;
    use crate::test_util::{local_addr, local_endpoint};

    struct Side {
        screen: Screen,
        endpoint: Endpoint,
        _router: Router,
        notices: Arc<Mutex<Vec<String>>>,
        gate: Gate,
    }

    async fn side() -> Side {
        let gate = Gate::contacts([]);
        let notices = Arc::new(Mutex::new(Vec::new()));
        let log = notices.clone();
        let screen = Screen::new(gate.clone(), Arc::new(|| {}), move |text, _| {
            log.lock().unwrap().push(text);
        });
        let endpoint = local_endpoint().await;
        let router = Router::builder(endpoint.clone())
            .accept(ALPN, screen.clone())
            .spawn();
        Side {
            screen,
            endpoint,
            _router: router,
            notices,
            gate,
        }
    }

    /// Two devices, of which the second is the first one's contact.
    async fn pair() -> (Side, Side) {
        let (a, b) = (side().await, side().await);
        a.gate.replace([b.endpoint.id()]);
        b.gate.replace([a.endpoint.id()]);
        (a, b)
    }

    /// Numbered test pictures, encoded for real.
    fn fake_capture(made: Arc<AtomicUsize>) -> Capture {
        let (tx, frames) = mpsc::channel(1);
        let switches = Arc::new(video::Switches::default());
        video::start_pattern(tx, switches.clone(), made);
        Capture { frames, switches }
    }

    /// Runs the sharing side with test pictures instead of the real screen.
    fn share(from: &Side, to: &Side) -> tokio::task::JoinHandle<Result<Option<String>>> {
        let (screen, endpoint, addr) = (
            from.screen.clone(),
            from.endpoint.clone(),
            local_addr(&to.endpoint),
        );
        tokio::spawn(async move {
            let conn = endpoint.connect(addr, ALPN).await?;
            let mut session = screen.claim(View::Inviting(conn.remote_id())).unwrap();
            screen
                .share_over(&conn, &mut session, || fake_capture(Arc::default()))
                .await
        })
    }

    async fn wait(what: &str, mut ok: impl FnMut() -> bool) {
        for _ in 0..1500 {
            if ok() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("timed out waiting for: {what}");
    }

    fn number(s: &Screen) -> u64 {
        match s.view() {
            View::Watching {
                picture: Some((n, _)),
                ..
            } => n,
            _ => 0,
        }
    }

    fn control(s: &Screen) -> ControlState {
        match s.view() {
            View::Sharing { control, .. } | View::Watching { control, .. } => control,
            _ => ControlState::None,
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn pictures_arrive_and_stopping_ends_both_sides() {
        let (a, b) = pair().await;
        let sharing = share(&a, &b);
        wait(
            "invitation",
            || matches!(b.screen.view(), View::Invited(p) if p == a.endpoint.id()),
        )
        .await;
        // Nothing is sent before the invitation is accepted.
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(matches!(a.screen.view(), View::Inviting(_)));
        b.screen.act(Action::Answer(true));
        wait("pictures", || number(&b.screen) > 20).await;
        assert!(matches!(
            a.screen.view(),
            View::Sharing { paused: false, .. }
        ));
        a.screen.act(Action::Stop);
        wait("the viewer to close", || {
            matches!(b.screen.view(), View::Idle)
        })
        .await;
        assert!(sharing.await.unwrap().unwrap().is_none());
        assert!(matches!(a.screen.view(), View::Idle));
        assert!(b.notices.lock().unwrap()[0].contains("has ended"));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn declining_sends_no_picture() {
        let (a, b) = pair().await;
        let sharing = share(&a, &b);
        wait("invitation", || matches!(b.screen.view(), View::Invited(_))).await;
        b.screen.act(Action::Answer(false));
        let text = sharing.await.unwrap().unwrap().unwrap();
        assert!(text.contains("declined"), "{text}");
        wait("idle", || matches!(b.screen.view(), View::Idle)).await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn strangers_cannot_invite() {
        let (a, b) = pair().await;
        b.gate.replace([]);
        assert!(share(&a, &b).await.unwrap().is_err());
        assert!(matches!(b.screen.view(), View::Idle));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_second_invitation_is_told_busy() {
        let (a, b) = pair().await;
        let c = side().await;
        b.gate.replace([a.endpoint.id(), c.endpoint.id()]);
        let _first = share(&a, &b);
        wait("invitation", || matches!(b.screen.view(), View::Invited(_))).await;
        let text = share(&c, &b).await.unwrap().unwrap().unwrap();
        assert!(text.contains("busy"), "{text}");
        assert!(matches!(b.screen.view(), View::Invited(p) if p == a.endpoint.id()));
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn removing_the_contact_ends_it() {
        let (a, b) = pair().await;
        let sharing = share(&a, &b);
        wait("invitation", || matches!(b.screen.view(), View::Invited(_))).await;
        b.screen.act(Action::Answer(true));
        wait("pictures", || number(&b.screen) > 3).await;
        a.gate.replace([]);
        wait("the viewer to close", || {
            matches!(b.screen.view(), View::Idle)
        })
        .await;
        let _ = sharing.await.unwrap();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn control_needs_permission() {
        let (a, b) = pair().await;
        let _sharing = share(&a, &b);
        wait("invitation", || matches!(b.screen.view(), View::Invited(_))).await;
        b.screen.act(Action::Answer(true));
        wait("pictures", || number(&b.screen) > 3).await;
        // Saying yes to nothing gives nothing.
        a.screen.act(Action::AllowControl(true));
        b.screen.act(Action::Input(Input::Key {
            key: Key::Char('q'),
            modifiers: Modifiers {
                command: true,
                ..Modifiers::default()
            },
        }));
        tokio::time::sleep(Duration::from_millis(200)).await;
        assert_eq!(control(&a.screen), ControlState::None);
        b.screen.act(Action::WantControl(true));
        wait("the request", || {
            control(&a.screen) == ControlState::Requested
        })
        .await;
        a.screen.act(Action::AllowControl(false));
        wait("the no", || {
            control(&a.screen) == ControlState::None && control(&b.screen) == ControlState::None
        })
        .await;
        // Asking again right away doesn't bother anyone.
        b.screen.act(Action::WantControl(true));
        wait("the automatic no", || {
            control(&b.screen) == ControlState::None
        })
        .await;
        assert_eq!(control(&a.screen), ControlState::None);
    }

    /// The promise: no picture unless the connection is direct.
    #[tokio::test(flavor = "multi_thread")]
    async fn losing_the_direct_connection_stops_the_picture() {
        let (a, b) = pair().await;
        let made = Arc::new(AtomicUsize::new(0));
        let (direct_tx, direct) = watch::channel(true);
        let (screen, endpoint, addr) = (
            a.screen.clone(),
            a.endpoint.clone(),
            local_addr(&b.endpoint),
        );
        let counter = made.clone();
        let _sharing = tokio::spawn(async move {
            let conn = endpoint.connect(addr, ALPN).await.unwrap();
            let mut session = screen
                .claim(View::Sharing {
                    peer: conn.remote_id(),
                    paused: true,
                    control: ControlState::None,
                })
                .unwrap();
            let (mut send, recv) = conn.open_bi().await.unwrap();
            net::write_frame(&mut send, &ToViewer::Invite)
                .await
                .unwrap();
            let mut messages = read_messages::<ToSharer>(recv);
            assert_eq!(messages.recv().await, Some(ToSharer::Accept));
            screen
                .stream(
                    &conn,
                    &mut send,
                    &mut messages,
                    &mut session,
                    direct,
                    fake_capture(counter),
                )
                .await
        });
        wait("invitation", || matches!(b.screen.view(), View::Invited(_))).await;
        b.screen.act(Action::Answer(true));
        wait("pictures", || number(&b.screen) > 5).await;

        direct_tx.send(false).unwrap();
        wait("paused", || {
            matches!(b.screen.view(), View::Watching { paused: true, .. })
        })
        .await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let (seen, encoded) = (number(&b.screen), made.load(Ordering::Relaxed));
        tokio::time::sleep(Duration::from_millis(700)).await;
        assert_eq!(
            number(&b.screen),
            seen,
            "a picture arrived while not direct"
        );
        assert_eq!(made.load(Ordering::Relaxed), encoded, "kept encoding");

        direct_tx.send(true).unwrap();
        wait("pictures again", || number(&b.screen) > seen + 5).await;
        assert!(matches!(
            b.screen.view(),
            View::Watching { paused: false, .. }
        ));
    }
}
