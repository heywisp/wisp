pub mod daemon;
mod socket;
mod store;

use std::collections::{BTreeMap, VecDeque};
use std::fs::OpenOptions;
use std::future::Future;
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot, watch};
use wisp_protocol::Pair;
use wisp_protocol::agents::BUSY_KIND;
use wisp_protocol::link::{
    self, CONTRACT, Exe, HOST_FIRST, HOST_LAST, REQUEST_RANGE, ToClient, ToHost, Welcome,
};
use wisp_protocol::{
    AgentEvent, ClientCommand, EARLIER_NOT_NEXT, InputId, Opening, REWIND_EARLIER, RejectKind,
    RequestId, RestartState, SessionView, jsonl, shown_model, shown_text,
};

pub use socket::{Admission, Socket, admit, bind, host_pid, runs_inside, same_user};
use store::Store;

pub const WAITING: usize = 64 << 20;
const BACKLOG: usize = 128;
const BUSY: &str = "the chat is busy; send that command again";
const SETTINGS: &str = "settings";
const WRITE_WAIT: Duration = Duration::from_secs(1);

pub struct Session {
    pub opening: Opening,
    pub view: SessionView,
    pub session: String,
    pub build: u64,
}

struct Line {
    text: String,
    counted: usize,
    last: bool,
}

enum Out {
    Ready(Vec<Line>),
    Building(oneshot::Receiver<Vec<Line>>, Option<Paged>),
}

fn opens(frames: &[ToClient]) -> bool {
    matches!(frames.first(), Some(ToClient::Opened { .. }))
}

fn unknown_usage(event: &AgentEvent) -> bool {
    matches!(event, AgentEvent::TurnEnded { outcome, .. } if outcome.completed_usage_unknown())
}

fn lines(frames: &[ToClient], counted: bool) -> Option<Vec<Line>> {
    frames
        .iter()
        .map(|frame| {
            let text = jsonl::line(frame).ok()?;
            Some(Line {
                counted: if counted { text.len() } else { 0 },
                text,
                last: matches!(frame, ToClient::Taken | ToClient::Ended { .. }),
            })
        })
        .collect()
}

fn publish(
    outbound: Option<&OutboundFn>,
    frames: &mut [ToClient],
    sink: impl FnOnce(&[ToClient]) -> bool,
) -> bool {
    let Some(outbound) = outbound else {
        return sink(frames);
    };
    let mut sink = Some(sink);
    let mut sent = false;
    outbound(frames, &mut |frames| {
        if let Some(sink) = sink.take() {
            sent = sink(frames);
        }
    });
    sent
}

struct Peer {
    output: mpsc::UnboundedSender<Out>,
    waiting: Arc<AtomicUsize>,
    stop: watch::Sender<bool>,
    accepted: bool,
    tail: bool,
    admission: Admission,
    drained: oneshot::Receiver<()>,
}

impl Peer {
    fn send(&self, frames: &[ToClient]) -> bool {
        let Some(lines) = lines(frames, true) else {
            self.stop.send_replace(true);
            return false;
        };
        let counted: usize = lines.iter().map(|line| line.counted).sum();
        self.waiting.fetch_add(counted, Ordering::Relaxed);
        let sent = self.output.send(Out::Ready(lines)).is_ok();
        if !sent {
            self.stop.send_replace(true);
        }
        sent
    }

    fn build(
        &self,
        outbound: Option<Outbound>,
        building: Arc<Mutex<()>>,
        frames: impl FnOnce() -> Option<Vec<ToClient>> + Send + 'static,
        paged: Option<Paged>,
    ) -> bool {
        let (built, receiver) = oneshot::channel();
        if self.output.send(Out::Building(receiver, paged)).is_err() {
            self.stop.send_replace(true);
            return false;
        }
        tokio::task::spawn_blocking(move || {
            let Some(mut frames) = frames() else {
                return;
            };
            let _turn = building.lock().unwrap_or_else(PoisonError::into_inner);
            publish(outbound.as_deref(), &mut frames, |frames| {
                lines(frames, false).is_some_and(|out| built.send(out).is_ok())
            });
        });
        true
    }

    fn behind(&self) -> bool {
        self.waiting.load(Ordering::Relaxed) > WAITING
    }
}

struct Paged {
    request: RequestId,
    earlier: Option<u64>,
}

struct PageRequest {
    own: RequestId,
    request: RequestId,
    before: u64,
}

enum Received {
    End {
        forced: bool,
    },
    Joined {
        peer: Peer,
        reply: oneshot::Sender<u64>,
    },
    Frame {
        id: u64,
        frame: Option<ToHost>,
    },
    Paged(Paged),
    Gone {
        id: u64,
    },
}

#[derive(Clone)]
pub struct Handle(mpsc::Sender<Received>);

impl Handle {
    pub async fn end(&self, forced: bool) -> bool {
        self.0.send(Received::End { forced }).await.is_ok()
    }
}

type OutboundFn = dyn Fn(&mut [ToClient], &mut dyn FnMut(&[ToClient])) + Send + Sync;
type Outbound = Arc<OutboundFn>;
type ExeFn = dyn Fn() -> Option<Exe> + Send + Sync;

pub struct Host {
    session: Session,
    outbound: Option<Outbound>,
    exe: Arc<ExeFn>,
    building: Arc<Mutex<()>>,
    first: bool,
    peers: BTreeMap<u64, Peer>,
    window: Option<u64>,
    earlier: Option<u64>,
    last_page: Option<u64>,
    paging: Option<PageRequest>,
    screen: bool,
    restart: Option<u64>,
    restart_view: Option<(tokio::time::Instant, AgentEvent)>,
    live: bool,
    pending: BTreeMap<RequestId, u64>,
    request: RequestId,
    store: Store,
    received: mpsc::Receiver<Received>,
    handle: Handle,
    queued: VecDeque<ClientCommand>,
    sending: BTreeMap<InputId, (u64, String)>,
    changing: BTreeMap<RequestId, (u64, RequestId)>,
    errors: PathBuf,
}

impl Host {
    pub fn new(session: Session) -> Self {
        let (sent, received) = mpsc::channel(BACKLOG);
        Self {
            session,
            outbound: None,
            exe: Arc::new(|| None),
            building: Arc::default(),
            first: true,
            peers: BTreeMap::new(),
            window: None,
            earlier: None,
            last_page: None,
            paging: None,
            screen: false,
            restart: None,
            restart_view: None,
            live: false,
            pending: BTreeMap::new(),
            request: HOST_FIRST,
            store: Store::default(),
            received,
            handle: Handle(sent),
            queued: VecDeque::from([ClientCommand::WindowGone]),
            sending: BTreeMap::new(),
            changing: BTreeMap::new(),
            errors: PathBuf::new(),
        }
    }

    #[must_use]
    pub fn with_outbound(
        mut self,
        outbound: impl Fn(&mut [ToClient], &mut dyn FnMut(&[ToClient])) + Send + Sync + 'static,
    ) -> Self {
        self.outbound = Some(Arc::new(outbound));
        self
    }

    #[must_use]
    pub fn with_exe(mut self, exe: impl Fn() -> Option<Exe> + Send + Sync + 'static) -> Self {
        self.exe = Arc::new(exe);
        self
    }

    pub fn handle(&self) -> Handle {
        self.handle.clone()
    }

    pub async fn run(
        mut self,
        socket: Socket,
        commands: mpsc::Sender<ClientCommand>,
        mut events: mpsc::Receiver<AgentEvent>,
    ) -> io::Result<Shutdown> {
        self.errors = link::error_file(socket.path());
        let mut next = 1_u64;
        loop {
            tokio::select! {
                accepted = socket.listener.accept() => {
                    let (stream, _) = accepted?;
                    if let Ok(admission) = admit(&stream, self.window.is_some()) {
                        let handle = self.handle();
                        tokio::spawn(async move {
                            serve_admitted(stream, handle, admission).await;
                        });
                    }
                }
                permit = commands.reserve(), if !self.queued.is_empty() => {
                    if let Ok(permit) = permit {
                        if let Some(command) = self.queued.pop_front() {
                            permit.send(command);
                        }
                    } else {
                        break;
                    }
                }
                event = events.recv() => match event {
                    Some(event) => {
                        let ready = matches!(event, AgentEvent::Restart { state: RestartState::Ready, .. });
                        self.event(event);
                        if ready && self.restart.is_some() {
                            return Ok(self.shutdown(socket, events, false, true, true));
                        }
                    },
                    None => break,
                },
                Some(received) = self.received.recv() => match received {
                    Received::Joined { peer, reply } => {
                        if next.checked_mul(REQUEST_RANGE).is_some_and(|n| n < HOST_LAST.0) {
                            self.peers.insert(next, peer);
                            if reply.send(next).is_err() {
                                self.gone(next);
                            }
                            next += 1;
                        }
                    }
                    Received::Paged(paged) => self.paged(paged),
                    Received::Gone { id } => self.gone(id),
                    Received::End { forced }
                    | Received::Frame { frame: Some(ToHost::End { forced }), .. } => {
                        return Ok(self.shutdown(socket, events, forced, true, false));
                    }
                    Received::Frame { id, frame: Some(ToHost::EndIfWindowless) } => {
                        if self.window.is_some() {
                            self.send(id, vec![ToClient::WindowOpen]);
                        } else {
                            return Ok(self.shutdown(socket, events, false, true, false));
                        }
                    }
                    Received::Frame { id, frame: Some(ToHost::Restart { wait }) }
                        if self.accepted(id) =>
                    {
                        if self.restart.is_some_and(|peer| peer != id) {
                            self.send(id, vec![ToClient::event(AgentEvent::rejected("this chat is in another restart"))]);
                        } else if !wait {
                            return Ok(self.shutdown(socket, events, false, true, true));
                        } else if self.restart.replace(id).is_none() {
                            self.queued.push_back(ClientCommand::GetReady { on: true });
                        }
                    }
                    Received::Frame { id, frame } => self.frame(id, frame),
                },
            }
        }
        Ok(self.shutdown(socket, events, false, false, false))
    }

    fn shutdown(
        mut self,
        socket: Socket,
        events: mpsc::Receiver<AgentEvent>,
        forced: bool,
        requested: bool,
        restart: bool,
    ) -> Shutdown {
        self.restart_view = None;
        let (force, forced) = watch::channel(forced);
        Shutdown {
            forced,
            requested,
            restart,
            force,
            socket,
            host: self,
            events,
        }
    }

    fn gone(&mut self, id: u64) {
        if let Some(peer) = self.peers.remove(&id) {
            peer.stop.send_replace(true);
        }
        if self.restart == Some(id) {
            self.restart = None;
            self.restart_view = None;
            self.queued.push_back(ClientCommand::GetReady { on: false });
        }
        if self.window == Some(id) {
            self.window = None;
            self.clear_edge();
            self.live = false;
            self.screen = false;
            self.queued.push_back(ClientCommand::WindowGone);
        }
    }

    fn clear_edge(&mut self) {
        self.earlier = None;
        self.last_page = None;
        self.paging = None;
    }

    fn send(&mut self, id: u64, frames: Vec<ToClient>) {
        self.send_batch(id, frames, None);
    }

    fn send_batch(&mut self, id: u64, mut frames: Vec<ToClient>, paged: Option<Paged>) {
        if self.window == Some(id)
            && opens(&frames)
            && let Some((at, event)) = &self.restart_view
        {
            let mut event = event.clone();
            if let AgentEvent::Restart { open, .. } = &mut event {
                wisp_protocol::age_unready(open, at.elapsed());
            }
            frames.push(ToClient::event(event));
        }
        if self.peers.get(&id).is_some_and(Peer::behind) {
            self.note_cut();
            self.gone(id);
        } else if let Some(peer) = self.peers.get(&id) {
            let sent = if opens(&frames) || paged.is_some() {
                peer.build(
                    self.outbound.clone(),
                    self.building.clone(),
                    move || Some(frames),
                    paged,
                )
            } else {
                publish(self.outbound.as_deref(), &mut frames, |out| peer.send(out))
            };
            if !sent {
                self.gone(id);
            }
        }
    }

    fn note_cut(&self) {
        if let Ok(mut file) = OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(&self.errors)
        {
            let time = jiff::Timestamp::now().strftime("%Y-%m-%dT%H:%M:%SZ");
            let size = WAITING >> 20;
            let _ = writeln!(
                file,
                "{time} window closed: it stopped reading, and more than {size} MiB was waiting for it"
            );
        }
    }

    fn own(&mut self) -> RequestId {
        let request = self.request;
        self.request.0 -= 1;
        request
    }

    fn forward(&mut self, peer: u64, mut command: ClientCommand) -> bool {
        let windowless = self.window != Some(peer);
        let request = command.request();
        if self.queued.len() >= BACKLOG
            || command
                .input_id()
                .is_some_and(|id| self.sending.contains_key(id))
            || (windowless
                && request.is_some_and(|request| {
                    self.changing.values().any(|held| *held == (peer, request))
                }))
        {
            let kind = Some(RejectKind::Other(BUSY_KIND.into()));
            let id = command.input_id().cloned();
            let frame = if windowless {
                ToClient::Receipt {
                    id,
                    request,
                    selection: None,
                    refused: kind,
                }
            } else {
                ToClient::event(AgentEvent::Rejected {
                    reason: BUSY.into(),
                    id,
                    kind,
                    request: None,
                })
            };
            self.send(peer, vec![frame]);
            return false;
        }
        if let ClientCommand::Send { id, text, .. } = &command {
            self.sending.insert(id.clone(), (peer, text.clone()));
        }
        if windowless && let ClientCommand::ChangeSettings { request, .. } = &mut command {
            let own = self.own();
            self.changing.insert(own, (peer, *request));
            *request = own;
        }
        self.queued.push_back(command);
        true
    }

    fn windowless(command: &ClientCommand) -> bool {
        match command {
            ClientCommand::Send {
                replaces: None,
                images,
                ..
            } => images.is_empty(),
            ClientCommand::Release => true,
            _ => command.changes_only_the_pair(),
        }
    }

    fn reserved(command: &ClientCommand) -> bool {
        command
            .request()
            .is_some_and(|request| request >= HOST_LAST)
    }

    fn page(&mut self, id: u64, request: RequestId, before: u64) {
        let refused = if self.earlier != Some(before) && self.last_page != Some(before) {
            AgentEvent::refused(request, EARLIER_NOT_NEXT)
        } else if self.paging.is_some() || self.queued.len() >= BACKLOG {
            AgentEvent::Rejected {
                reason: BUSY.into(),
                id: None,
                kind: Some(RejectKind::Other(BUSY_KIND.into())),
                request: Some(request),
            }
        } else {
            let own = self.own();
            self.queued.push_back(ClientCommand::DescribeEarlier {
                request: own,
                before,
            });
            self.paging = Some(PageRequest {
                own,
                request,
                before,
            });
            return;
        };
        self.send(id, vec![ToClient::event(refused)]);
    }

    fn paged(&mut self, paged: Paged) {
        if self
            .paging
            .as_ref()
            .is_some_and(|page| page.own == paged.request)
            && let Some(page) = self.paging.take()
        {
            self.last_page = Some(page.before);
            if self.earlier == Some(page.before) {
                self.earlier = paged.earlier;
            }
        }
    }

    fn frame(&mut self, id: u64, frame: Option<ToHost>) {
        match frame {
            Some(ToHost::Hello { contract, tail, .. }) => {
                let Some(peer) = self.peers.get_mut(&id) else {
                    return;
                };
                peer.accepted = contract == CONTRACT;
                peer.tail = tail;
                let frame = if peer.accepted {
                    ToClient::Welcome(Welcome {
                        contract: CONTRACT,
                        build: self.session.build,
                        wisp: self.session.opening.version.clone(),
                        session: self.session.session.clone(),
                        first_request: RequestId(id * REQUEST_RANGE),
                        folder: self.session.opening.cwd.clone().into(),
                        window: self.window.is_some(),
                        restart: true,
                    })
                } else {
                    ToClient::Refused {
                        contract: CONTRACT,
                        wisp: self.session.opening.version.clone(),
                    }
                };
                self.send(id, vec![frame]);
            }
            Some(ToHost::Open) if self.accepted(id) => self.open(id),
            Some(ToHost::OpenLive) if self.accepted(id) => self.open_live(id),
            Some(ToHost::Exe) if self.accepted(id) => {
                let exe = self.exe.clone();
                let report = move || Some(vec![ToClient::Exe(exe()?)]);
                if let Some(peer) = self.peers.get(&id)
                    && !peer.build(self.outbound.clone(), self.building.clone(), report, None)
                {
                    self.gone(id);
                }
            }
            Some(ToHost::Command(command))
                if self.window == Some(id)
                    && self.live
                    && self.accepted(id)
                    && !Self::reserved(&command) =>
            {
                let host_only = match command {
                    ClientCommand::GetReady { .. } => {
                        Some("only the host can get this chat ready for a restart")
                    }
                    ClientCommand::WindowGone | ClientCommand::WindowOpened => {
                        Some("only the host can say whether a window shows this chat")
                    }
                    _ => None,
                };
                if let Some(reason) = host_only {
                    self.send(id, vec![ToClient::event(AgentEvent::rejected(reason))]);
                } else if let ClientCommand::DescribeEarlier { request, before } = command {
                    self.page(id, request, before);
                } else if let ClientCommand::Rewind { to, request } = command
                    && self.earlier.is_some_and(|earlier| to.turn() <= earlier)
                {
                    self.send(
                        id,
                        vec![ToClient::event(AgentEvent::Rejected {
                            id: None,
                            request: Some(request),
                            kind: Some(RejectKind::NotRewindable),
                            reason: REWIND_EARLIER.into(),
                        })],
                    );
                } else {
                    self.forward(id, command);
                }
            }
            Some(ToHost::Command(command))
                if self.window != Some(id)
                    && self.accepted(id)
                    && Self::windowless(&command)
                    && !Self::reserved(&command) =>
            {
                let release = matches!(command, ClientCommand::Release);
                if !self.refuse_unchecked(id) && self.forward(id, command) {
                    drop(self.startup());
                    if release {
                        self.send(
                            id,
                            vec![ToClient::Receipt {
                                id: None,
                                request: None,
                                selection: None,
                                refused: None,
                            }],
                        );
                    }
                }
            }
            Some(ToHost::End { .. }) => {}
            _ => self.send(
                id,
                vec![ToClient::event(AgentEvent::rejected(
                    "this chat does not recognize that command",
                ))],
            ),
        }
    }

    fn accepted(&self, id: u64) -> bool {
        self.peers.get(&id).is_some_and(|peer| peer.accepted)
    }

    fn startup(&mut self) -> Option<SessionView> {
        std::mem::take(&mut self.first).then(|| std::mem::take(&mut self.session.view))
    }

    fn open_with(&mut self, id: u64, mut frames: Vec<ToClient>) {
        let (earlier, unknown) = if let Some(ToClient::Opened { view, .. }) = frames.first() {
            (view.earlier, view.events.iter().any(unknown_usage))
        } else {
            (None, false)
        };
        self.earlier = earlier;
        if unknown {
            frames.insert(1, ToClient::WindowOpen);
        }
        self.send(id, frames);
        self.live = self.window == Some(id);
    }

    fn refuse_unchecked(&mut self, id: u64) -> bool {
        let unchecked = self
            .peers
            .get(&id)
            .is_some_and(|peer| peer.admission == Admission::Unchecked);
        if unchecked && self.window.is_some() {
            self.gone(id);
            true
        } else {
            false
        }
    }

    fn open(&mut self, id: u64) {
        if self.window == Some(id) || self.refuse_unchecked(id) {
            return;
        }
        if let Some(previous) = self.window.take() {
            self.send(previous, vec![ToClient::Taken]);
            if !self.screen {
                self.queued.push_back(ClientCommand::WindowGone);
            }
        }
        self.window = Some(id);
        self.clear_edge();
        self.screen = true;
        self.queued.push_back(ClientCommand::WindowOpened);
        self.live = false;
        if let Some(view) = self.startup() {
            let mut frames = vec![ToClient::Opened {
                opening: Box::new(self.session.opening.clone()),
                view,
                now: None,
            }];
            frames.extend(
                self.store
                    .since(&SessionView::default(), &[])
                    .into_iter()
                    .map(ToClient::event),
            );
            self.open_with(id, frames);
        } else {
            let request = self.own();
            self.pending.insert(request, id);
            let tail = self.peers.get(&id).is_some_and(|peer| peer.tail);
            self.queued
                .push_back(ClientCommand::DescribeSession { request, tail });
        }
    }

    fn open_live(&mut self, id: u64) {
        if self.window.is_some() {
            self.send(id, vec![ToClient::WindowOpen]);
            return;
        }
        self.window = Some(id);
        self.clear_edge();
        drop(self.startup());
        self.open_with(id, vec![ToClient::OpenedLive]);
    }

    fn receipt(&mut self, event: &AgentEvent) -> Option<(u64, ToClient)> {
        let (id, refused) = match event {
            AgentEvent::InputAccepted { id, text, .. }
                if self.sending.get(id).is_some_and(|(_, sent)| sent == text) =>
            {
                (id, None)
            }
            AgentEvent::Rejected {
                id: Some(id),
                kind: Some(kind),
                ..
            } => (id, Some(kind)),
            _ => return None,
        };
        let (id, (peer, _)) = self.sending.remove_entry(id)?;
        (self.window != Some(peer)).then(|| {
            (
                peer,
                ToClient::Receipt {
                    id: Some(id),
                    request: None,
                    selection: None,
                    refused: refused.cloned(),
                },
            )
        })
    }

    fn event(&mut self, mut event: AgentEvent) {
        let answer = match &event {
            AgentEvent::SessionSnapshot { answers, .. } => Some(*answers),
            AgentEvent::Rejected { request, .. } => *request,
            _ => None,
        };
        if let Some(id) = answer.and_then(|request| self.pending.remove(&request)) {
            if self.window == Some(id) {
                if let AgentEvent::SessionSnapshot {
                    view, now, state, ..
                } = event
                {
                    let mut opening = self.session.opening.clone();
                    opening.start = None;
                    let replay = self.store.since(&view, &state);
                    let mut frames = vec![ToClient::Opened {
                        opening: Box::new(opening),
                        view,
                        now: Some(now),
                    }];
                    frames.extend(state.into_iter().chain(replay).map(ToClient::event));
                    self.open_with(id, frames);
                } else {
                    self.gone(id);
                }
            }
            if self.pending.is_empty() {
                self.store.trim();
            }
            return;
        }
        let changed = match &event {
            AgentEvent::SettingsChanged { answers, .. } => *answers,
            AgentEvent::Rejected { request, .. } => *request,
            _ => None,
        };
        if let Some((peer, request)) = changed.and_then(|request| self.changing.remove(&request)) {
            let selection = match &event {
                AgentEvent::SettingsChanged {
                    endpoint,
                    model,
                    effort,
                    ..
                } => Some(Pair {
                    endpoint: shown_text(endpoint).to_owned(),
                    model: shown_model(model).to_owned(),
                    effort: *effort,
                }),
                _ => None,
            };
            let rejected = matches!(event, AgentEvent::Rejected { .. });
            let refused = rejected.then(|| RejectKind::Other(SETTINGS.into()));
            self.send(
                peer,
                vec![ToClient::Receipt {
                    id: None,
                    request: Some(request),
                    selection,
                    refused,
                }],
            );
            if rejected {
                return;
            }
        }
        match &mut event {
            AgentEvent::HistoryPage { answers, view } => {
                if let Some((id, page)) = self.window.zip(self.paging.as_ref())
                    && page.own == *answers
                {
                    let paged = Paged {
                        request: *answers,
                        earlier: view.earlier,
                    };
                    *answers = page.request;
                    self.send_batch(id, vec![ToClient::event(event)], Some(paged));
                }
                return;
            }
            AgentEvent::Rejected {
                request: Some(request),
                ..
            } if *request >= HOST_LAST => {
                if let Some((id, page)) = self.window.zip(self.paging.as_ref())
                    && page.own == *request
                {
                    *request = page.request;
                    self.paging = None;
                    self.send(id, vec![ToClient::event(event)]);
                }
                return;
            }
            _ => {}
        }
        if let Some(request) = event.private_auth_request()
            && self.window != Some(request.0 / REQUEST_RANGE)
        {
            return;
        }
        if let AgentEvent::Restart { state, .. } = &event {
            self.restart_view = (*state != RestartState::Cancelled && self.restart.is_some())
                .then(|| (tokio::time::Instant::now(), event.clone()));
            if let Some(id) = self.restart {
                self.send(id, vec![ToClient::event(event.clone())]);
            }
        } else {
            self.store.push(event.clone(), !self.pending.is_empty());
        }
        if let Some((peer, receipt)) = self.receipt(&event) {
            self.send(peer, vec![receipt]);
        }
        if self.live
            && let Some(id) = self.window
        {
            self.send(id, vec![ToClient::event(event)]);
        }
    }
}

pub struct Shutdown {
    pub forced: watch::Receiver<bool>,
    pub requested: bool,
    pub restart: bool,
    force: watch::Sender<bool>,
    socket: Socket,
    host: Host,
    events: mpsc::Receiver<AgentEvent>,
}

impl Shutdown {
    pub fn finish(
        self,
        saved: impl Future<Output = bool>,
    ) -> std::pin::Pin<Box<impl Future<Output = bool>>> {
        Box::pin(async move {
            let Self {
                requested,
                restart,
                force,
                socket,
                mut host,
                mut events,
                ..
            } = self;
            let forward = |host: &mut Host, event| {
                if restart {
                    host.event(event);
                }
            };
            let mut saved = std::pin::pin!(saved);
            let saved = loop {
                let draining = !events.is_closed() || !events.is_empty();
                tokio::select! {
                    saved = &mut saved => break saved,
                    event = events.recv(), if draining => {
                        if let Some(event) = event {
                            forward(&mut host, event);
                        }
                    },
                    Some(received) = host.received.recv() => match received {
                        Received::End { forced: true }
                        | Received::Frame { frame: Some(ToHost::End { forced: true }), .. } => {
                            force.send_replace(true);
                        },
                        Received::Gone { id } => host.gone(id),
                        _ => {},
                    },
                }
            };
            while let Ok(event) = events.try_recv() {
                forward(&mut host, event);
            }
            drop(socket);
            if requested {
                let _ = std::fs::remove_file(&host.errors);
                for peer in host.peers.values() {
                    let mut frames = Vec::new();
                    if restart {
                        frames.push(ToClient::Restarting);
                    }
                    frames.push(ToClient::Ended { saved });
                    peer.send(&frames);
                }
                let by = tokio::time::Instant::now() + WRITE_WAIT;
                for peer in host.peers.values_mut() {
                    if tokio::time::timeout_at(by, &mut peer.drained)
                        .await
                        .is_err()
                    {
                        peer.stop.send_replace(true);
                    }
                }
            }
            saved
        })
    }
}

pub async fn serve<S: AsyncRead + AsyncWrite + Unpin>(stream: S, handle: Handle) {
    serve_admitted(stream, handle, Admission::Unchecked).await;
}

async fn serve_admitted<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    handle: Handle,
    admission: Admission,
) {
    let (output, mut outgoing) = mpsc::unbounded_channel();
    let waiting = Arc::new(AtomicUsize::new(0));
    let (stop, mut stopped) = watch::channel(false);
    let (finished, drained) = oneshot::channel();
    let peer = Peer {
        output,
        waiting: waiting.clone(),
        stop,
        accepted: false,
        tail: false,
        admission,
        drained,
    };
    let (reply, joined) = oneshot::channel();
    if handle
        .0
        .send(Received::Joined { peer, reply })
        .await
        .is_err()
    {
        return;
    }
    let Ok(id) = joined.await else {
        return;
    };
    let (reader, mut writer) = tokio::io::split(stream);
    let mut lines = BufReader::new(reader).lines();
    loop {
        tokio::select! {
            _ = stopped.changed() => break,
            out = outgoing.recv() => {
                let (batch, paged) = match out {
                    None => break,
                    Some(Out::Ready(batch)) => (batch, None),
                    Some(Out::Building(pending, paged)) => tokio::select! {
                        _ = stopped.changed() => break,
                        built = pending => match built {
                            Ok(batch) => (batch, paged),
                            Err(_) => break,
                        },
                    },
                };
                if !write(&mut writer, &mut stopped, &waiting, batch).await {
                    break;
                }
                if let Some(paged) = paged
                    && handle.0.send(Received::Paged(paged)).await.is_err()
                {
                    break;
                }
            }
            line = lines.next_line() => {
                let Ok(Some(line)) = line else {
                    break;
                };
                let received = Received::Frame { id, frame: link::read(&line) };
                if handle.0.send(received).await.is_err() {
                    break;
                }
            }
        }
    }
    let _ = finished.send(());
    let _ = handle.0.send(Received::Gone { id }).await;
}

async fn write<W: AsyncWrite + Unpin>(
    writer: &mut W,
    stopped: &mut watch::Receiver<bool>,
    waiting: &AtomicUsize,
    lines: Vec<Line>,
) -> bool {
    for line in lines {
        let sent = tokio::select! {
            _ = stopped.changed() => false,
            sent = writer.write_all(line.text.as_bytes()) => sent.is_ok(),
        };
        if !sent {
            return false;
        }
        waiting.fetch_sub(line.counted, Ordering::Relaxed);
        if line.last {
            return false;
        }
    }
    true
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    reason = "fixture and link failures fail the test"
)]
#[tokio::test]
async fn an_answered_page_keeps_its_rewind_edge_until_written() {
    use tokio::io::AsyncReadExt;
    use wisp_protocol::RewindPoint;

    let id = 1;
    let mut host = Host::new(Session {
        opening: serde_json::from_str(include_str!(
            "../../wisp-protocol/tests/fixtures/opening.json"
        ))
        .unwrap(),
        view: SessionView {
            earlier: Some(4),
            pages: true,
            ..SessionView::default()
        },
        session: "abcd-1234".into(),
        build: 1,
    });
    let (client, server) = tokio::io::duplex(16);
    let serving = tokio::spawn(serve(server, host.handle.clone()));
    let Received::Joined { mut peer, reply } = host.received.recv().await.unwrap() else {
        unreachable!()
    };
    peer.accepted = true;
    host.peers.insert(id, peer);
    reply.send(id).unwrap();
    host.frame(id, Some(ToHost::Open));
    let mut client = BufReader::new(client);
    let mut line = String::new();
    client.read_line(&mut line).await.unwrap();
    assert!(matches!(link::read(&line), Some(ToClient::Opened { .. })));
    host.queued.clear();
    host.frame(
        id,
        Some(ToHost::Command(ClientCommand::DescribeEarlier {
            request: RequestId(9),
            before: 4,
        })),
    );
    let Some(ClientCommand::DescribeEarlier {
        request: answers, ..
    }) = host.queued.pop_front()
    else {
        unreachable!()
    };
    host.event(AgentEvent::HistoryPage {
        answers,
        view: SessionView {
            earlier: Some(2),
            pages: true,
            ..SessionView::default()
        },
    });
    let first = client.read_u8().await.unwrap();
    assert!(host.received.try_recv().is_err());
    let request = RequestId(10);
    let rewind = ClientCommand::Rewind {
        request,
        to: RewindPoint::Turn { turn: 3 },
    };
    host.frame(id, Some(ToHost::Command(rewind.clone())));
    assert_eq!(host.earlier, Some(4));
    assert!(host.queued.is_empty());
    line.clear();
    line.push(char::from(first));
    client.read_line(&mut line).await.unwrap();
    assert!(
        matches!(link::read::<ToClient>(&line), Some(ToClient::Event(event))
        if matches!(*event, AgentEvent::HistoryPage { answers: RequestId(9), .. }))
    );
    let Received::Paged(note) = host.received.recv().await.unwrap() else {
        unreachable!()
    };
    host.paged(note);
    assert_eq!(host.earlier, Some(2));
    line.clear();
    client.read_line(&mut line).await.unwrap();
    assert!(
        matches!(link::read::<ToClient>(&line), Some(ToClient::Event(event))
        if matches!(&*event, AgentEvent::Rejected { request: Some(answer), reason, .. } if *answer == request && reason == REWIND_EARLIER))
    );
    host.frame(id, Some(ToHost::Command(rewind.clone())));
    assert_eq!(host.queued.pop_front(), Some(rewind));
    drop(client);
    serving.await.unwrap();
}
