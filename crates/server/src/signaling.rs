mod calls;
use crate::clock::Clock;
use crate::media::{MediaNotice, MediaNotices, MediaPort, Order, Reservation};
use crate::rtp::SocketPair;
use crate::runner::Flow;
use crate::storage::{PlaybackMedia, StoragePort};
use crate::{
    CallKey, ControlError, Controller, Effect, IncomingCall, MediaOwner, Milestone, Runner, Signal,
};
use rusterisk_api::{ChannelId, MediaUri};
use rusterisk_config::{Config, Dtmf};
use rusterisk_core::{AudioGate, DtmfCommand, MediaTaskToken, PeerMediaDirection, Wake};
use rusterisk_media::{AudioTarget, Gate};
use rusterisk_sip::{
    Datagram, DatagramOrigin, Engine, Outbound, Output, RejectReason, SipEvent, StreamFlowId,
};
use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;

use tokio::sync::watch;
use tokio::task::JoinSet;
mod attended;
mod cleanup;
mod early_media;
mod external_media;
mod media;
use media::{AnsweredAttachment, MediaAdmission, PendingWebRtc, PreparedAnswer};
#[cfg(test)]
mod negotiation_tests;
mod outbound;
mod pending;
use pending::{Held, Outcome, Pending, Waiting};
#[cfg(test)]
mod playback_admission_tests;
mod publication;
#[cfg(test)]
mod shutdown_tests;
#[cfg(test)]
mod silent_media_tests;
#[cfg(test)]
mod state_size_tests;
pub(crate) use publication::{NativePreparation, NativePreparedSignaling};
mod recording;
mod refer_routes;
mod registrations;
mod resolver;
pub(crate) mod sip_websocket;
#[cfg(test)]
mod stream_tests;
mod transport;
pub use sip_websocket::SipWebSocketPort;
#[cfg(test)]
mod sip_websocket_tests;
mod websocket;
pub(crate) use websocket::{PreparedClients as PreparedWebSocketProfiles, PreparedWebSocketClient};

struct Listener {
    name: String,
    engine: Engine,
}
struct Active {
    listener: usize,
    media: MediaAdmission,
    digits: DigitDelivery,
    direction_reply: Option<DirectionReply>,
}

struct DirectionReply {
    direction: PeerMediaDirection,
    transmission: transport::DeferredTransmission,
}

enum DigitDelivery {
    Media,
    Signaling(VecDeque<DtmfCommand>),
}

impl DigitDelivery {
    fn new(mode: Dtmf) -> Self {
        match mode {
            Dtmf::Rfc4733 => Self::Media,
            Dtmf::Info => Self::Signaling(VecDeque::with_capacity(8)),
        }
    }

    fn queue_mut(&mut self) -> Option<&mut VecDeque<DtmfCommand>> {
        match self {
            Self::Media => None,
            Self::Signaling(queue) => Some(queue),
        }
    }

    fn wake(&self) -> Wake {
        match self {
            Self::Media => Wake::Idle,
            Self::Signaling(queue) => queue
                .front()
                .map_or(Wake::Idle, |command| command.sequence.wake()),
        }
    }
}

// The media orders that signaling holds while the media queue is full, which is one more queue.
const OWED_MEDIA: usize = 128;

// Signaling cleanup ends within the runtime shutdown deadline, as the separate signaling task did.
const SIGNALING_CLEANUP: std::time::Duration = std::time::Duration::from_secs(10);

// Outbound registrations leave at most one packet per interval when more than one is due.
const REGISTRATION_INTERVAL_MS: u64 = 20;

fn due(wake: Wake, now: u64) -> bool {
    match wake {
        Wake::Now => true,
        Wake::At(at) => at <= now,
        Wake::Idle => false,
    }
}
struct Received {
    listener: usize,
    peer: SocketAddr,
    route: transport::DeliveryRoute,
    bytes: Vec<u8>,
}

impl Received {
    fn route(&self) -> transport::DeliveryRoute {
        self.route
    }
}

type PlaybackResult = (MediaOwner, MediaTaskToken, Result<(), ControlError>);

pub struct Signaling {
    records: crate::call_records::CallRecords<calls::Resources>,
    config: Config,
    native_profiles: crate::call_profiles::BoundNativeProfiles,
    startup_native_profiles: crate::call_profiles::BoundNativeProfiles,
    publication: Option<publication::NativePublication>,
    controller: Controller,
    // The call decisions that this task applies in the same turn as its signaling.
    control: Runner,
    media: MediaPort,
    // Media orders that wait, in order, for room in the media queue.
    owed: VecDeque<Order>,
    notices: MediaNotices,
    listeners: Vec<Listener>,
    network: transport::Network,
    registrations: registrations::Registrations,
    registration_paced: u64,
    native_jobs: JoinSet<outbound::Completion>,
    resolver: Result<resolver::DestinationResolver, ControlError>,
    resolution_cache: resolver::ResolutionCache,
    media_serial: u64,
    refer_routes: BTreeMap<(usize, rusterisk_sip::ReferKey), refer_routes::ReferRoute>,
    stream_jobs: JoinSet<external_media::StreamCompletion>,
    websocket_jobs: JoinSet<websocket::Completion>,
    websocket_clients: websocket::PreparedClients,
    storage: Option<StoragePort>,
    playbacks: JoinSet<PlaybackResult>,
    recordings: JoinSet<recording::Completion>,
}

fn failure(error: impl std::fmt::Display) -> ControlError {
    ControlError::Adapter(error.to_string())
}
// The call that an effect names, which holds the effect while it waits for the media task.
// An effect that names a task token or a bridge passes, and the media task keeps its order.
fn effect_call(effect: &Effect) -> Option<&CallKey> {
    match effect {
        Effect::RejectRefer { source, .. } | Effect::ReferProgress { source, .. } => Some(source),
        Effect::RecordMedia { owner, .. }
        | Effect::EndRecording { owner, .. }
        | Effect::PlayMedia { owner, .. } => match owner {
            MediaOwner::Channel(key) => Some(key),
            MediaOwner::Bridge { .. } => None,
        },
        Effect::ConnectWebSocket { key, .. }
        | Effect::ReserveWebSocket { key }
        | Effect::ConnectAudioSocket { key, .. }
        | Effect::ConnectExternalRtp { key, .. }
        | Effect::StartMusic { key, .. }
        | Effect::PrepareEarlyMusic { key, .. }
        | Effect::MusicClassUnavailable { key }
        | Effect::Playback { key, .. }
        | Effect::Dtmf { key, .. }
        | Effect::Gate { key, .. }
        | Effect::PeerDirection { key, .. }
        | Effect::Answer { key }
        | Effect::Ring { key }
        | Effect::Start { key, .. }
        | Effect::Release { key } => Some(key),
        Effect::ControlRecording { .. }
        | Effect::ControlPlayback { .. }
        | Effect::Bridge { .. }
        | Effect::ReleaseBridge { .. }
        | Effect::DialBridge { .. } => None,
    }
}

fn key(id: String, generation: u64) -> Result<CallKey, ControlError> {
    Ok(CallKey {
        id: ChannelId::try_from(id)?,
        generation,
    })
}

pub(super) fn peer_direction(direction: rusterisk_sip::Direction) -> PeerMediaDirection {
    match direction {
        rusterisk_sip::Direction::SendRecv => PeerMediaDirection::SendReceive,
        rusterisk_sip::Direction::SendOnly => PeerMediaDirection::SendOnly,
        rusterisk_sip::Direction::RecvOnly => PeerMediaDirection::ReceiveOnly,
        rusterisk_sip::Direction::Inactive => PeerMediaDirection::Inactive,
    }
}

fn audio_gate(gate: AudioGate) -> Gate {
    match gate {
        AudioGate::Open => Gate::Open,
        AudioGate::IncomingMuted => Gate::IncomingMuted,
        AudioGate::OutgoingMuted => Gate::OutgoingMuted,
        AudioGate::Closed => Gate::Closed,
    }
}

impl Signaling {
    pub fn websocket_port(&self) -> SipWebSocketPort {
        self.network.websocket_port()
    }

    pub fn with_storage(mut self, storage: StoragePort) -> Self {
        self.storage = Some(storage);
        self
    }

    pub(crate) fn configuration_generation(&self) -> rusterisk_core::SettingsGeneration {
        self.control.configuration_generation()
    }

    #[cfg(test)]
    pub(crate) fn control_for_test(&mut self) -> &mut Runner {
        &mut self.control
    }

    // Serves the call decisions until the future resolves, and leaves their effects queued.
    #[cfg(test)]
    pub(crate) async fn control_until<T>(
        &mut self,
        future: impl std::future::Future<Output = T>,
    ) -> Result<T, ControlError> {
        let mut future = std::pin::pin!(future);
        loop {
            tokio::select! {
                biased;
                output = &mut future => return Ok(output),
                input = self.control.next() => {
                    let now = self.controller.clock().now_ms()?;
                    if self.control.handle(input, now)? == Flow::Stop {
                        return Err(ControlError::Adapter("Control stopped".into()));
                    }
                    self.control.settle(now)?;
                }
            }
        }
    }

    // Serves the call decisions until one of them queues an effect.
    #[cfg(test)]
    pub(crate) async fn next_effect_for_test(&mut self) -> Result<Effect, ControlError> {
        loop {
            if let Some(effect) = self.control.take_effect() {
                return Ok(effect);
            }
            let input = self.control.next().await;
            let now = self.controller.clock().now_ms()?;
            if self.control.handle(input, now)? == Flow::Stop {
                return Err(ControlError::Adapter("Control stopped".into()));
            }
            self.control.settle(now)?;
        }
    }

    #[cfg(test)]
    pub(crate) fn queued_effect_for_test(&mut self) -> Option<Effect> {
        self.control.take_effect()
    }

    // Waits for a native job and serves the call decisions that the job asks for meanwhile.
    #[cfg(test)]
    pub(in crate::signaling) async fn native_job_for_test(
        &mut self,
    ) -> Result<Option<Result<outbound::Completion, tokio::task::JoinError>>, ControlError> {
        loop {
            tokio::select! {
                biased;
                completed = self.native_jobs.join_next() => return Ok(completed),
                input = self.control.next() => {
                    let now = self.controller.clock().now_ms()?;
                    if self.control.handle(input, now)? == Flow::Stop {
                        return Err(ControlError::Adapter("Control stopped".into()));
                    }
                    self.control.settle(now)?;
                }
            }
        }
    }

    // Replaces the call decisions with a configured form of themselves.
    pub(crate) fn with_control(mut self, update: impl FnOnce(Runner) -> Runner) -> Self {
        let control = self.control;
        self.control = update(control);
        self
    }

    // Replaces the call decisions with a configured form of themselves, or reports why it failed.
    pub fn try_with_control(
        mut self,
        update: impl FnOnce(Runner) -> Result<Runner, ControlError>,
    ) -> Result<Self, ControlError> {
        let control = self.control;
        self.control = update(control)?;
        Ok(self)
    }

    pub async fn bind(
        mut config: Config,
        controller: Controller,
        control: Runner,
        media: MediaPort,
        notices: MediaNotices,
    ) -> Result<Self, ControlError> {
        if config.transports.len() > rusterisk_config::MAX_TRANSPORTS {
            return Err(ControlError::Capacity);
        }
        let registrations = registrations::Registrations::new(&config)?;
        let websocket_clients = websocket::PreparedClients::new(&config.websocket.clients)?;
        let requested = config.transports.clone();
        let network = transport::Network::bind(&mut config).await?;
        let native_profiles = network.native_profiles(&requested)?;
        let mut listeners = Vec::with_capacity(config.transports.len());
        for transport in &config.transports {
            let mut scoped = config.clone();
            scoped
                .endpoints
                .retain(|endpoint| endpoint.transport == transport.name);
            let mut seed = [0; 32];
            getrandom::fill(&mut seed).map_err(failure)?;
            listeners.push(Listener {
                name: transport.name.clone(),
                engine: Engine::new(scoped, seed).with_transport(transport.protocol),
            });
        }
        let control = control
            .compose()
            .with_native_profiles(native_profiles.clone())?
            .with_websocket_profiles(websocket_clients.clone())?;
        Ok(Self {
            config,
            startup_native_profiles: native_profiles.clone(),
            native_profiles,
            publication: None,
            controller,
            control,
            media,
            owed: VecDeque::new(),
            notices,
            listeners,
            network,
            registrations,
            registration_paced: 0,
            records: crate::call_records::CallRecords::new(),

            native_jobs: JoinSet::new(),
            resolver: resolver::DestinationResolver::system(),
            resolution_cache: resolver::ResolutionCache::default(),

            media_serial: 0,
            refer_routes: BTreeMap::new(),

            stream_jobs: JoinSet::new(),

            websocket_jobs: JoinSet::new(),
            websocket_clients,
            storage: None,
            playbacks: JoinSet::new(),
            recordings: JoinSet::new(),
        })
    }

    pub fn listeners(&self) -> Result<Vec<(String, SocketAddr)>, ControlError> {
        self.listeners
            .iter()
            .enumerate()
            .map(|(index, listener)| Ok((listener.name.clone(), self.network.local_addr(index)?)))
            .collect()
    }

    async fn transmit(
        &mut self,
        listener: usize,
        datagrams: Vec<Datagram>,
    ) -> Result<(), ControlError> {
        for packet in datagrams {
            match packet.origin() {
                DatagramOrigin::Direct => {
                    if !self.network.send_packet(listener, packet).await? {
                        tracing::debug!("signaling delivery flow is closed");
                    }
                }
                DatagramOrigin::Refer(reference) => {
                    if let Some(route) = self.refer_delivery(listener, reference) {
                        if self.network.send_on(route, packet).await? {
                            continue;
                        }
                    }
                    self.cancel_refer_wire(listener, reference)?;
                }
            }
        }
        Ok(())
    }

    // Applies a signal to the call decisions at once, so that decisions follow the order of their inputs.
    async fn notify(&mut self, signal: Signal) -> Result<(), ControlError> {
        if !self.controller.is_stopping() {
            let now = self.controller.clock().now_ms()?;
            self.control.activity.control.turn(false, 0);
            self.control.apply_signal(signal, now)?;
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) async fn output_for_test(
        &mut self,
        listener: usize,
        output: Output,
        now: u64,
    ) -> Result<(), ControlError> {
        self.output(listener, output, now).await
    }

    async fn output(
        &mut self,
        listener: usize,
        output: Output,
        now: u64,
    ) -> Result<(), ControlError> {
        self.prune_refer_routes(listener, now)?;
        let mut datagrams = output.datagrams;
        for event in &output.events {
            if let SipEvent::PeerDirection {
                id,
                generation,
                direction,
            } = event
            {
                let key = key(id.clone(), *generation)?;
                if datagrams.len() != 1 {
                    return Err(ControlError::Invalid("Expected one direction answer"));
                }
                let datagram = datagrams.pop().ok_or(ControlError::Capacity)?;
                if let Some(call) = self.records.get_mut(calls::ACTIVE, &key) {
                    if call.direction_reply.is_some() {
                        return Err(ControlError::Conflict("Media negotiation already pending"));
                    }
                    call.direction_reply = Some(DirectionReply {
                        direction: peer_direction(*direction),
                        transmission: self.network.defer(listener, datagram)?,
                    });
                }
            }
        }
        datagrams.retain(|packet| {
            !self
                .records
                .iter(calls::ACTIVE)
                .map(|(_, value)| value)
                .any(|call| {
                    call.direction_reply
                        .as_ref()
                        .is_some_and(|reply| reply.transmission.matches(listener, packet))
                })
        });
        self.transmit(listener, datagrams).await?;
        for event in output.events {
            self.sip_event(listener, event, now).await?;
        }
        Ok(())
    }

    // The call that an event names, which holds the event while it waits for the media task.
    fn event_call(&self, event: &SipEvent) -> Result<Option<CallKey>, ControlError> {
        match event {
            SipEvent::ForkTeardownFailed { id, generation, .. }
            | SipEvent::AttendedTransferRequested { id, generation, .. }
            | SipEvent::BlindTransferRequested { id, generation, .. }
            | SipEvent::PeerDirection { id, generation, .. }
            | SipEvent::DtmfReceived { id, generation, .. }
            | SipEvent::Ringing { id, generation }
            | SipEvent::Answered { id, generation, .. }
            | SipEvent::Ended { id, generation, .. } => key(id.clone(), *generation).map(Some),
            SipEvent::IncomingEnded { id, .. } => Ok(self
                .records
                .iter(calls::MEDIA)
                .map(|(key, _)| key)
                .find(|key| key.id.as_str() == id)
                .cloned()),
            SipEvent::ReferSubscriptionEnded { .. }
            | SipEvent::EndpointContact { .. }
            | SipEvent::Incoming { .. } => Ok(None),
        }
    }

    async fn sip_event(
        &mut self,
        listener: usize,
        event: SipEvent,
        now: u64,
    ) -> Result<(), ControlError> {
        let call = self.event_call(&event)?;
        match self.hold(call, Held::Event { listener, event }).await? {
            Some(Held::Event { listener, event }) => self.apply_event(listener, event, now).await,
            Some(Held::Effect(_)) | None => Ok(()),
        }
    }

    async fn apply_event(
        &mut self,
        listener: usize,
        event: SipEvent,
        now: u64,
    ) -> Result<(), ControlError> {
        let settings = self.registrations.settings_epoch;
        {
            match event {
                SipEvent::AttendedTransferRequested {
                    id,
                    generation,
                    refer,
                } => {
                    self.admit_attended_refer(listener, id, generation, refer, now)
                        .await?;
                }
                SipEvent::BlindTransferRequested {
                    id,
                    generation,
                    refer,
                } => {
                    self.admit_refer(listener, id, generation, refer, now)
                        .await?;
                }
                SipEvent::ReferSubscriptionEnded { refer } => self.settle_refer(listener, refer),
                SipEvent::ForkTeardownFailed {
                    id,
                    generation,
                    failure,
                } => {
                    tracing::warn!(channel = %id, generation, ?failure, "forked SIP dialog teardown failed");
                }
                SipEvent::EndpointContact {
                    endpoint,
                    generation,
                    presence,
                } => match settings {
                    Some(settings) => {
                        let now = self.controller.clock().now_ms()?;
                        match self
                            .control
                            .endpoint_observation(settings, endpoint, presence, now)?
                        {
                            Ok(()) => {}
                            Err(ControlError::Conflict(_) | ControlError::NotFound(_)) => {
                                tracing::debug!("stale endpoint contact observation rejected");
                                return Ok(());
                            }
                            Err(error) => return Err(error),
                        }
                    }
                    None => {
                        self.notify(Signal::EndpointContact {
                            key: crate::EndpointKey {
                                resource: endpoint,
                                generation,
                            },
                            presence,
                        })
                        .await?;
                    }
                },
                SipEvent::PeerDirection {
                    id,
                    generation,
                    direction,
                } => {
                    let direction = peer_direction(direction);
                    self.notify(Signal::PeerDirection {
                        key: key(id, generation)?,
                        direction,
                    })
                    .await?;
                }
                SipEvent::DtmfReceived {
                    id,
                    generation,
                    digit,
                    duration_ms,
                } => {
                    let key = key(id, generation)?;
                    // A full media queue loses this digit for recordings and keeps the call.
                    if let Err(error) = self.media.received_digit(key.clone(), digit) {
                        tracing::warn!(channel = %key.id.as_str(), generation = key.generation, %error, "received digit not delivered to the media task");
                    }
                    self.notify(Signal::DtmfReceived {
                        key,
                        digit,
                        duration_ms,
                    })
                    .await?;
                }
                SipEvent::Ringing { id, generation } => {
                    self.notify(Signal::Milestone {
                        key: key(id, generation)?,
                        milestone: Milestone::Ringing,
                    })
                    .await?
                }
                SipEvent::Answered {
                    id,
                    generation,
                    session,
                } => {
                    let key = key(id, generation)?;
                    let direction = peer_direction(session.direction);
                    let events = session.telephone.map(|format| format.events());
                    match self.queue_answered_attachment(&key, &session) {
                        Ok(AnsweredAttachment::Existing) => {
                            self.answered(key, direction, events, Ok(())).await?;
                        }
                        Ok(AnsweredAttachment::Pending(release)) => {
                            self.pend(
                                key,
                                release.serial,
                                Waiting::Answered {
                                    direction,
                                    events,
                                    release,
                                },
                                now,
                            )?;
                        }
                        Ok(AnsweredAttachment::Missing) => {
                            let output = self.listeners[listener]
                                .engine
                                .cancel(key.id.as_str(), key.generation, now)
                                .map_err(failure)?;
                            self.transmit(listener, output.datagrams).await?;
                        }
                        Err(error) => {
                            self.answered(key, direction, events, Err(error)).await?;
                        }
                    }
                }
                SipEvent::Ended {
                    id,
                    generation,
                    cause,
                } => {
                    self.notify(Signal::Terminated {
                        key: key(id, generation)?,
                        cause,
                    })
                    .await?
                }
                SipEvent::Incoming {
                    id,
                    endpoint,
                    caller,
                    context,
                    extension,
                    ..
                } => {
                    let incoming = IncomingCall {
                        id: ChannelId::try_from(id.clone())?,
                        endpoint,
                        caller,
                        context,
                        extension,
                        target: crate::IncomingTarget::Dialplan,
                    };
                    match self.admit(listener, incoming).await {
                        Ok((key, direction)) => {
                            self.notify(Signal::PeerDirection { key, direction })
                                .await?
                        }
                        Err(error) => {
                            let reason = match error {
                                ControlError::Capacity => RejectReason::Busy,
                                ControlError::NotFound(_) | ControlError::EndpointTechnology(_) => {
                                    RejectReason::NoRoute
                                }
                                ControlError::Unsupported => RejectReason::Unsupported,
                                ControlError::Invalid(_)
                                | ControlError::Unprocessable(_)
                                | ControlError::InvalidState(_)
                                | ControlError::Conflict(_)
                                | ControlError::BridgeExists(_)
                                | ControlError::Unauthorized
                                | ControlError::Forbidden
                                | ControlError::ServiceClosed
                                | ControlError::Configuration(_)
                                | ControlError::Encoding(_)
                                | ControlError::PreconditionRequired
                                | ControlError::Adapter(_) => RejectReason::Rejected,
                            };
                            let rejected = self.listeners[listener]
                                .engine
                                .reject(&id, reason, now)
                                .map_err(failure)?;
                            self.transmit(listener, rejected.datagrams).await?;
                        }
                    }
                }
                SipEvent::IncomingEnded { id, cause } => {
                    let key = self
                        .records
                        .iter(calls::ACTIVE)
                        .map(|(key, _)| key)
                        .find(|key| key.id.as_str() == id)
                        .cloned();
                    if let Some(key) = key {
                        self.notify(Signal::Terminated { key, cause }).await?;
                    }
                }
            }
        }
        Ok(())
    }

    async fn admit(
        &mut self,
        listener: usize,
        incoming: IncomingCall,
    ) -> Result<(CallKey, PeerMediaDirection), ControlError> {
        if self.records.iter(calls::ACTIVE).count()
            + self.records.iter(calls::EXTERNAL).count()
            + self.records.iter(calls::STREAM).count()
            + self.records.iter(calls::WEBSOCKET).count()
            >= 64
        {
            return Err(ControlError::Capacity);
        }
        if !self.admitting() {
            return Err(ControlError::Capacity);
        }
        let profile = crate::call_profiles::NativeMediaProfile::capture(
            &self.config,
            &incoming.endpoint,
            &self.native_profiles,
        )?;
        let dtmf = profile.dtmf;
        let direction = peer_direction(
            self.listeners[listener]
                .engine
                .pending(incoming.id.as_str())
                .ok_or(ControlError::NotFound("Incoming offer not found"))?
                .session
                .direction,
        );
        let now = self.controller.clock().now_ms()?;
        let key = self.control.incoming_call(incoming, now)??;
        self.records.insert(
            calls::ACTIVE,
            key.clone(),
            Active {
                listener,
                media: MediaAdmission::Incoming(profile),
                digits: DigitDelivery::new(dtmf),
                direction_reply: None,
            },
        )?;
        Ok((key, direction))
    }

    async fn start(
        &mut self,
        key: CallKey,
        endpoint: String,
        call: outbound::CallStart,
        profile: crate::NativeCallProfile,
        settings: rusterisk_core::SettingsGeneration,
        now: u64,
    ) -> Result<(), ControlError> {
        let epoch = self
            .registrations
            .settings_epoch
            .map(|_| transport::ProfileEpoch::Settings(settings))
            .unwrap_or(transport::ProfileEpoch::Configuration(
                self.registrations.generation(),
            ));
        self.queue_native_profile(key, endpoint, call, profile, epoch, now)
    }

    async fn start_resolved(
        &mut self,
        key: CallKey,
        native: outbound::NativeStart,
        call: outbound::CallStart,
        resolved_peer: Option<SocketAddr>,
        flow: Option<StreamFlowId>,
        now: u64,
    ) -> Result<(), ControlError> {
        if self.records.iter(calls::ACTIVE).count()
            + self.records.iter(calls::EXTERNAL).count()
            + self.records.iter(calls::STREAM).count()
            + self.records.iter(calls::WEBSOCKET).count()
            >= 64
        {
            return Err(ControlError::Capacity);
        }
        let outbound::NativeStart {
            endpoint,
            prepared,
            media: profile,
            binding,
        } = native;
        let listener = binding.listener();
        let bind = if profile.bind_ip().is_unspecified() {
            let peer = match (prepared.destination(), resolved_peer) {
                (rusterisk_sip::Destination::Registered(peer), None) => *peer,
                (rusterisk_sip::Destination::Static(_), Some(peer)) => peer,
                (rusterisk_sip::Destination::Registered(_), Some(_))
                | (rusterisk_sip::Destination::Static(_), None) => {
                    return Err(ControlError::Invalid("Signaling destination changed"))
                }
            };
            media::local_ip(peer)?
        } else {
            profile.bind_ip()
        };
        let sockets = SocketPair::bind_for_slot(
            bind,
            profile.rtp.start,
            profile.rtp.end,
            key.handle().slot(),
        )
        .map_err(failure)?;
        let local = sockets.local_addr().map_err(failure)?;
        let local_rtp = profile.advertised(local);
        let dtmf = profile.dtmf;
        let outbound::CallStart { caller } = call;
        let outbound = Outbound {
            id: key.id.as_str().into(),
            generation: key.generation,
            endpoint,
            caller,
            local_rtp,
        };
        let engine = &mut self.listeners[listener].engine;
        let (pending, output) = if profile.webrtc {
            let offer = crate::webrtc::WebRtcOffer::new(
                sockets,
                local_rtp,
                &profile.codecs,
                tokio::time::Instant::now().into_std(),
            )
            .map_err(failure)?;
            let description =
                rusterisk_sip::WebRtcDescription::parse(offer.description()).map_err(failure)?;
            let output = match flow {
                Some(flow) => engine.originate_prepared_on_flow(
                    outbound,
                    prepared,
                    resolved_peer,
                    Some(&description),
                    flow,
                    now,
                ),
                None => engine.originate_prepared(
                    outbound,
                    prepared,
                    resolved_peer,
                    Some(&description),
                    now,
                ),
            }
            .map_err(failure)?;
            (MediaAdmission::WebRtc(PendingWebRtc::Offer(offer)), output)
        } else {
            let output = match flow {
                Some(flow) => engine.originate_prepared_on_flow(
                    outbound,
                    prepared,
                    resolved_peer,
                    None,
                    flow,
                    now,
                ),
                None => engine.originate_prepared(outbound, prepared, resolved_peer, None, now),
            }
            .map_err(failure)?;
            (MediaAdmission::Rtp(sockets), output)
        };
        self.records.insert(
            calls::ACTIVE,
            key,
            Active {
                listener,
                media: pending,
                digits: DigitDelivery::new(dtmf),
                direction_reply: None,
            },
        )?;
        self.output(listener, output, now).await
    }

    async fn effect(&mut self, effect: Effect, now: u64) -> Result<(), ControlError> {
        let call = effect_call(&effect).cloned();
        match self.hold(call, Held::Effect(effect)).await? {
            Some(Held::Effect(effect)) => self.apply_effect(effect, now).await,
            Some(Held::Event { .. }) | None => Ok(()),
        }
    }

    async fn apply_effect(&mut self, effect: Effect, now: u64) -> Result<(), ControlError> {
        match effect {
            Effect::RejectRefer {
                source,
                refer,
                failure,
            } => self.reject_refer(&source, refer, failure, now).await?,
            Effect::ReferProgress {
                source,
                refer,
                token,
                progress,
            } => {
                self.progress_refer(&source, refer, token, progress, now)
                    .await?
            }
            Effect::ConnectWebSocket {
                key,
                settings,
                client: _,
                options,
                channel_variables,
            } => {
                let prepared = self
                    .control
                    .websocket_profile(&key, settings)
                    .and_then(crate::control::WebSocketStartCapsule::into_profile);
                let started = match prepared {
                    Ok(prepared) => {
                        self.start_websocket(key.clone(), prepared, options, channel_variables)
                    }
                    Err(ControlError::Conflict(_) | ControlError::NotFound(_)) => {
                        tracing::debug!(channel = %key.id, generation = key.generation, "WebSocket start key rejected");
                        return Ok(());
                    }
                    Err(error) => Err(error),
                };
                if let Err(error) = started {
                    self.notify(Signal::WebSocketAdmitted {
                        key,
                        result: Err(error),
                    })
                    .await?;
                }
            }
            Effect::ReserveWebSocket { key } => {
                self.records.insert(calls::EXTERNAL, key.clone(), ())?;
                self.notify(Signal::DtmfReady {
                    key,
                    events: u16::MAX,
                })
                .await?;
            }
            Effect::ConnectAudioSocket { key, target } => {
                if let Err(error) = self.start_audio_socket(key.clone(), target) {
                    self.notify(Signal::AudioSocketAdmitted {
                        key,
                        result: Err(error),
                    })
                    .await?;
                }
            }
            Effect::ConnectExternalRtp { key, target } => {
                match self.start_external_rtp(key.clone(), target) {
                    Ok((local, release)) => {
                        self.pend(
                            key,
                            release.serial,
                            Waiting::External { local, release },
                            now,
                        )?;
                    }
                    Err(error) => {
                        self.notify(Signal::ExternalRtpAdmitted {
                            key,
                            result: Err(error),
                        })
                        .await?;
                    }
                }
            }
            Effect::RecordMedia {
                owner,
                token,
                name,
                options,
            } => {
                self.start_recording(owner, token, name, options, now)
                    .await?;
            }
            Effect::ControlRecording { token, operation } => {
                if let Err(error) = self.media.control_recording(token, operation) {
                    tracing::warn!(?token, %error, "recording control failed");
                }
            }
            Effect::EndRecording { token, mode, .. } => {
                self.order(Order::EndRecording { token, mode })?
            }
            Effect::Dtmf { key, command } => {
                if self.records.get(calls::EXTERNAL, &key).is_some()
                    || self
                        .records
                        .get(calls::ACTIVE, &key)
                        .is_some_and(|call| matches!(call.digits, DigitDelivery::Media))
                {
                    match self.media.send_sequence(key.clone(), command) {
                        Ok(()) => return Ok(()),
                        Err(error) => {
                            tracing::warn!(channel = %key.id, generation = key.generation, %error, "digit command admission failed")
                        }
                    }
                    self.notify(Signal::DtmfFinished {
                        key,
                        token: command.token,
                    })
                    .await?;
                    return Ok(());
                }
                if let Some(queue) = self
                    .records
                    .get_mut(calls::ACTIVE, &key)
                    .and_then(|call| call.digits.queue_mut())
                {
                    if queue.iter().any(|pending| pending.token == command.token) {
                        return Ok(());
                    }
                    if queue.len() < 8 {
                        queue.push_back(command);
                        return Ok(());
                    }
                    tracing::warn!(channel = %key.id, generation = key.generation, "digit command queue full");
                }
                self.notify(Signal::DtmfFinished {
                    key,
                    token: command.token,
                })
                .await?;
            }
            Effect::Gate {
                key,
                gate,
                generated_audio_gate,
            } => {
                self.order(Order::Gate {
                    key,
                    gate: audio_gate(gate),
                    generated_audio_gate: audio_gate(generated_audio_gate),
                })?;
            }
            Effect::PeerDirection {
                key,
                direction,
                gate,
                generated_audio_gate,
            } => {
                let serial = self.next_serial();
                let order = match self.media.direction_order(
                    key.clone(),
                    direction,
                    audio_gate(gate),
                    audio_gate(generated_audio_gate),
                    serial,
                ) {
                    Ok(order) => order,
                    Err(error) => return self.direction_applied(key, direction, Err(error)).await,
                };
                self.order(order)?;
                self.pend(key, serial, Waiting::Direction { direction }, now)?;
            }
            Effect::Answer { key } => {
                if let Err(error) = self.answer(&key, now).await {
                    tracing::warn!(channel = %key.id, generation = key.generation, %error, "incoming answer failed");
                    self.notify(Signal::Terminated { key, cause: 21 }).await?;
                }
            }
            Effect::Ring { key } => {
                if let Some(call) = self.records.get(calls::ACTIVE, &key) {
                    let listener = call.listener;
                    if self.listeners[listener]
                        .engine
                        .pending(key.id.as_str())
                        .is_some()
                    {
                        let output = self.listeners[listener]
                            .engine
                            .ring_at(key.id.as_str(), now)
                            .map_err(failure)?;
                        self.transmit(listener, output.datagrams).await?;
                    }
                }
            }
            Effect::Start {
                key,
                endpoint,
                caller,
                settings,
            } => {
                if self.records.get(calls::ACTIVE, &key).is_some()
                    || self.records.get(calls::NATIVE, &key).is_some()
                {
                    return Ok(());
                }
                let capsule = self.control.native_profile(&key, settings);
                let profile = match capsule {
                    Ok(capsule) => capsule.into_profile(),
                    Err(ControlError::Conflict(_) | ControlError::NotFound(_)) => {
                        tracing::debug!(channel = %key.id, generation = key.generation, "native start key rejected");
                        return Ok(());
                    }
                    Err(error) => Err(error),
                };
                let started = match profile {
                    Ok(profile) => {
                        self.start(
                            key.clone(),
                            endpoint,
                            outbound::CallStart { caller },
                            profile,
                            settings,
                            now,
                        )
                        .await
                    }
                    Err(error) => Err(error),
                };
                if let Err(error) = started {
                    tracing::warn!(channel = %key.id.as_str(), generation = key.generation, %error, "outgoing call failed");
                    self.notify(Signal::Terminated { key, cause: 21 }).await?;
                }
            }
            Effect::Playback { key, token, media } => {
                let media = rusterisk_api::SoundId::try_from(media)
                    .map(PlaybackMedia::Sound)
                    .map_err(|_| ControlError::Invalid("Invalid sound name"));
                self.start_playback(MediaOwner::Channel(key), token, media)
                    .await?;
            }
            Effect::PlayMedia {
                owner,
                token,
                media,
                language,
                options,
            } => {
                let media = match media {
                    MediaUri::Sound(name) if !language.is_empty() => ChannelId::try_from(language)
                        .map(|language| PlaybackMedia::LocalizedSound { name, language })
                        .map_err(ControlError::from),
                    MediaUri::Sound(name) => Ok(PlaybackMedia::Sound(name)),
                    MediaUri::Recording(name) => Ok(PlaybackMedia::Recording(name)),
                };
                self.start_playback_with_options(owner, token, media, options)
                    .await?;
            }
            Effect::StartMusic {
                key,
                token,
                selection,
            } => {
                self.start_music(key, token, selection).await?;
            }
            Effect::PrepareEarlyMusic { key, token } => {
                let result = match self.start_early_media(&key, token, now) {
                    Ok(true) => return Ok(()),
                    Ok(false) => Ok(()),
                    Err(error) => {
                        tracing::warn!(channel = %key.id, generation = key.generation, ?token, %error, "early media preparation failed");
                        Err(error)
                    }
                };
                self.notify(Signal::EarlyMediaPrepared { key, token, result })
                    .await?;
            }
            Effect::MusicClassUnavailable { key } => {
                tracing::warn!(channel = %key.id, generation = key.generation, "music class lookup failed; current source retained");
            }
            Effect::ControlPlayback { token, operation } => self
                .media
                .control_playback(token, operation)
                .map_err(failure)?,
            Effect::Release { key } => {
                self.cancel_native(&key);
                if let Some(pending) = self.records.remove(calls::WEBSOCKET, &key) {
                    pending.cancel.send_replace(true);
                }
                if let Some(pending) = self.records.remove(calls::STREAM, &key) {
                    pending.cancel.send_replace(true);
                }
                self.records.remove(calls::EXTERNAL, &key);
                if let Some(call) = self.records.remove(calls::ACTIVE, &key) {
                    let output = self.terminate(call.listener, &key, now).map_err(failure)?;
                    self.transmit(call.listener, output.datagrams).await?;
                }
                self.order(Order::Release(key))?;
            }
            Effect::Bridge {
                id,
                generation,
                channels,
            } => {
                tracing::debug!(bridge = %id, generation, "bridge membership changed");
                self.order(Order::bridge(generation, channels).map_err(failure)?)?;
            }
            Effect::ReleaseBridge { generation } => self.order(Order::ReleaseBridge(generation))?,
            Effect::DialBridge {
                parent,
                generation,
                peer,
            } => match peer {
                Some(peer) => self.order(
                    Order::bridge(generation, [parent, peer].into_iter().collect())
                        .map_err(failure)?,
                )?,
                None => self.order(Order::ReleaseBridge(generation))?,
            },
        }
        Ok(())
    }

    async fn start_playback(
        &mut self,
        owner: MediaOwner,
        token: MediaTaskToken,
        media: Result<PlaybackMedia, ControlError>,
    ) -> Result<(), ControlError> {
        self.start_playback_with_options(owner, token, media, Default::default())
            .await
    }

    async fn music_failed(
        &mut self,
        owner: MediaOwner,
        token: MediaTaskToken,
        error: ControlError,
    ) -> Result<(), ControlError> {
        tracing::warn!(?owner, ?token, %error, "music source admission failed");
        self.notify(Signal::MediaPlaybackFinished {
            owner,
            token,
            completion: crate::PlaybackCompletion::Failed,
        })
        .await
    }

    async fn playback_completed(
        &mut self,
        (owner, token, result): PlaybackResult,
    ) -> Result<(), ControlError> {
        let completion = match result {
            Ok(()) => crate::PlaybackCompletion::Completed,
            Err(error) => {
                tracing::warn!(?owner, ?token, %error, "playback failed");
                crate::PlaybackCompletion::Failed
            }
        };
        self.notify(Signal::MediaPlaybackFinished {
            owner,
            token,
            completion,
        })
        .await
    }

    async fn reap_ready_playback(&mut self) -> Result<(), ControlError> {
        if let Some(completed) = self.playbacks.try_join_next() {
            self.playback_completed(completed.map_err(failure)?).await?;
        }
        Ok(())
    }

    async fn start_music(
        &mut self,
        key: CallKey,
        token: MediaTaskToken,
        selection: Result<crate::storage::MusicSelection, ControlError>,
    ) -> Result<(), ControlError> {
        let owner = MediaOwner::Channel(key.clone());
        let selection = match selection {
            Ok(selection) => selection,
            Err(error) => return self.music_failed(owner, token, error).await,
        };
        if !self.records.get(calls::ACTIVE, &key).is_some()
            && !self.records.get(calls::EXTERNAL, &key).is_some()
        {
            return self
                .music_failed(
                    owner,
                    token,
                    ControlError::NotFound("Channel media unavailable"),
                )
                .await;
        }
        if self.playbacks.len() >= 64 {
            self.reap_ready_playback().await?;
        }
        if self.playbacks.len() >= 64 {
            return self
                .music_failed(owner, token, ControlError::Capacity)
                .await;
        }
        let Some(storage) = self.storage.clone() else {
            return self
                .music_failed(owner, token, ControlError::Unsupported)
                .await;
        };
        let class = selection.class_name().to_owned();
        let Reservation {
            admission,
            completed,
        } = match self.media.queue_music(key, token, class) {
            Ok(queued) => queued,
            Err(error) => return self.music_failed(owner, token, failure(error)).await,
        };
        let port = self.media.clone();
        let controller = self.controller.clone();
        self.playbacks.spawn(async move {
            let result = async {
                let cursor = admission.wait().await.map_err(failure)?;
                let source = storage
                    .play_selected_music(selection, cursor)
                    .await
                    .map_err(failure)?;
                port.attach_playback(token, source).await.map_err(failure)?;
                controller
                    .signal(Signal::MediaPlaybackStarted {
                        owner: owner.clone(),
                        token,
                    })
                    .await?;
                completed.await.map_err(failure)?.map_err(failure)
            }
            .await;
            if result.is_err() {
                if let Err(error) = port.stop_playback(token) {
                    tracing::warn!(?owner, ?token, %error, "music reservation cleanup deferred");
                }
            }
            (owner, token, result)
        });
        Ok(())
    }

    async fn start_playback_with_options(
        &mut self,
        owner: MediaOwner,
        token: MediaTaskToken,
        media: Result<PlaybackMedia, ControlError>,
        options: rusterisk_api::PlaybackOptions,
    ) -> Result<(), ControlError> {
        let available = match &owner {
            MediaOwner::Channel(key) => {
                self.records.get(calls::ACTIVE, key).is_some()
                    || self.records.get(calls::EXTERNAL, key).is_some()
            }
            MediaOwner::Bridge { .. } => true,
        };
        if self.playbacks.len() >= 64 {
            self.reap_ready_playback().await?;
        }
        match &self.storage {
            Some(storage) if self.playbacks.len() < 64 && available => {
                let storage = storage.clone();
                let port = self.media.clone();
                let controller = self.controller.clone();
                let queued = port.queue_playback(
                    match &owner {
                        MediaOwner::Channel(key) => AudioTarget::Channel(key.clone()),
                        MediaOwner::Bridge { generation, .. } => AudioTarget::Bridge(*generation),
                    },
                    token,
                    options,
                );
                let Reservation {
                    admission,
                    completed,
                } = match queued {
                    Ok(queued) => queued,
                    Err(error) => {
                        tracing::warn!(?owner, ?token, %error, "playback reservation failed");
                        self.notify(Signal::MediaPlaybackFinished {
                            owner,
                            token,
                            completion: crate::PlaybackCompletion::Failed,
                        })
                        .await?;
                        return Ok(());
                    }
                };
                self.playbacks.spawn(async move {
                        let result = async {
                            admission.wait().await.map_err(failure)?;
                            let source = storage
                                .play(media?)
                                .await
                                .map_err(failure)?;
                            port
                                .attach_playback(token, source)
                                .await
                                .map_err(failure)?;
                            controller.signal(Signal::MediaPlaybackStarted { owner: owner.clone(), token }).await?;
                            completed.await.map_err(failure)?.map_err(failure)
                        }
                        .await;
                        if result.is_err() {
                            if let Err(error) = port.stop_playback(token) {
                                tracing::warn!(?owner, ?token, %error, "failed playback reservation cleanup deferred");
                            }
                        }
                        (owner, token, result)
                    });
            }
            Some(_) | None => {
                tracing::warn!(?owner, ?token, "playback admission failed");
                self.notify(Signal::MediaPlaybackFinished {
                    owner,
                    token,
                    completion: crate::PlaybackCompletion::Failed,
                })
                .await?;
            }
        }
        Ok(())
    }

    async fn answer(&mut self, key: &CallKey, now: u64) -> Result<(), ControlError> {
        if self.records.get(calls::EXTERNAL, key).is_some() {
            return Ok(());
        }
        let Some((listener, output)) = self.incoming_answer(key, now)? else {
            return Ok(());
        };
        self.output(listener, output, now).await
    }

    fn terminate(
        &mut self,
        listener: usize,
        key: &CallKey,
        now: u64,
    ) -> Result<Output, rusterisk_sip::SipError> {
        let engine = &mut self.listeners[listener].engine;
        if engine.pending(key.id.as_str()).is_some() {
            engine.reject(key.id.as_str(), RejectReason::Rejected, now)
        } else {
            engine.cancel(key.id.as_str(), key.generation, now)
        }
    }

    fn wake(&self, now: u64) -> Wake {
        let engines = self.listeners.iter().fold(Wake::Idle, |wake, listener| {
            wake.earliest(listener.engine.wake())
        });
        let digits = self
            .records
            .iter(calls::ACTIVE)
            .map(|(_, value)| value)
            .fold(engines, |wake, call| wake.earliest(call.digits.wake()));
        digits
            .earliest(self.pending_wake())
            .earliest(match self.registration_wake(now) {
                Wake::At(at) => Wake::At(at.max(self.registration_paced)),
                Wake::Now => Wake::At(self.registration_paced),
                Wake::Idle => Wake::Idle,
            })
    }

    async fn turn(&mut self, now: u64, clock: Clock) -> Result<(), ControlError> {
        for listener in 0..self.listeners.len() {
            if due(self.listeners[listener].engine.wake(), now) {
                let output = self.listeners[listener].engine.tick(now).map_err(failure)?;
                self.output(listener, output, now).await?;
            }
        }
        self.digit_tick(now).await?;
        self.expire_pending(now).await?;
        if now >= self.registration_paced && self.registration_turn(now).await? {
            self.registration_paced = clock.now_ms()?.saturating_add(REGISTRATION_INTERVAL_MS);
        }
        Ok(())
    }

    async fn digit_tick(&mut self, now: u64) -> Result<(), ControlError> {
        let keys: Vec<_> = self
            .records
            .iter(calls::ACTIVE)
            .map(|(key, _)| key)
            .cloned()
            .collect();
        for key in keys {
            let Some(call) = self.records.get_mut(calls::ACTIVE, &key) else {
                continue;
            };
            let Some(command) = call.digits.queue_mut().and_then(|queue| queue.front_mut()) else {
                continue;
            };
            let tone = command.sequence.advance(now).map_err(ControlError::from)?;
            let mut finished = command.sequence.finished();
            let token = command.token;
            let listener = call.listener;
            if let Some(tone) = tone {
                let result = match self.listeners[listener].engine.send_info(
                    key.id.as_str(),
                    key.generation,
                    tone.digit,
                    tone.duration_ms,
                    now,
                ) {
                    Ok(output) => self.transmit(listener, output.datagrams).await,
                    Err(error) => Err(failure(error)),
                };
                if let Err(error) = result {
                    tracing::warn!(channel = %key.id, generation = key.generation, %error, "digit command failed");
                    finished = true;
                }
            }
            if finished {
                self.records
                    .get_mut(calls::ACTIVE, &key)
                    .ok_or(ControlError::Capacity)?
                    .digits
                    .queue_mut()
                    .ok_or(ControlError::Conflict("Signaling owns digit timing"))?
                    .pop_front();
                self.notify(Signal::DtmfFinished { key, token }).await?;
            }
        }
        Ok(())
    }

    async fn serve(
        &mut self,
        stop: &mut watch::Receiver<bool>,
        clock: Clock,
    ) -> Result<(), ControlError> {
        let mut overdue = crate::overdue::Overdue::every(REGISTRATION_INTERVAL_MS);
        let mut decisions = crate::overdue::Overdue::every(crate::runner::OVERDUE_RETRY_MS);
        let publication_stopped = stop.clone();
        let mut before = self.control.wake()?;
        loop {
            if *stop.borrow() {
                break;
            }
            // Every input ends with the call decisions settled and their effects applied.
            // The loop does this before it waits, so an input that continues early still has it.
            let now = clock.now_ms()?;
            self.control.settle(now)?;
            if let Err(error) = self.apply_effects(now).await {
                if *stop.borrow() {
                    break;
                }
                return Err(error);
            }
            decisions.settled(before, self.control.wake()?, now);
            let signaling_timer = overdue.timer(self.wake(clock.now_ms()?));
            let control_timer = decisions.timer(self.control.wake()?);
            let timer = signaling_timer.earliest(control_timer);
            let mut signaling_work = true;
            let mut signaling_late = false;
            let mut drops = 0;
            before = self.control.wake()?;
            let (prepared, commands) = match &mut self.publication {
                Some(publication) => (
                    Some(&mut publication.receiver.prepared),
                    Some(&mut publication.receiver.commands),
                ),
                None => (None, None),
            };
            tokio::select! {
                prepared = publication::receive(prepared, &publication_stopped) => match prepared? {
                    Some(prepared) => self.stage_native_settings(prepared)?,
                    None => break,
                },
                command = publication::receive(commands, &publication_stopped) => match command? {
                    Some(command) => {
                        let now = clock.now_ms()?;
                        self.native_publication(command, now)?;
                    }
                    None => break,
                },
                changed = stop.changed() => if changed.is_err() || *stop.borrow() { break; },
                input = self.control.next() => {
                    signaling_work = false;
                    let now = clock.now_ms()?;
                    if self.control.handle(input, now)? == Flow::Stop { break; }
                },
                packet = self.network.next() => {
                    let now = clock.now_ms()?;
                    match packet? {
                        transport::Input::Upgrade(request) => {
                            let admitting = self.admitting();
                            self.network.admit_upgrade(request, &self.config.origins, admitting);
                        },
                        transport::Input::Packet(packet) => {
                            if self.registration_received(&packet, now) {
                                self.control.activity.signaling.turn(false, 0);
                                continue;
                            }
                            let engine = &mut self.listeners[packet.listener].engine;
                            let output = match packet.route().flow()? {
                                Some(flow) => engine.receive_on_flow(&packet.bytes, packet.peer, flow, now),
                                None => engine.receive(&packet.bytes, packet.peer, now),
                            };
                            match output {
                            Ok(output) => self.output(packet.listener, output, now).await?,
                            Err(error) => {
                                drops = 1;
                                self.network.refuse(packet.route());
                                tracing::debug!(transport = %self.listeners[packet.listener].name, %error, "signaling input refused");
                            }
                            }
                        },
                        transport::Input::Closed { key, result } => {
                            self.registration_closed(key);
                            if let Err(error) = result { tracing::debug!(transport = %self.listeners[key.listener].name, %error, "signaling stream closed"); }
                            let output = self.listeners[key.listener].engine.disconnected_flow(key.flow()?);
                            self.output(key.listener, output, now).await?;
                        },
                        transport::Input::Prepared(prepared) => {
                            if self.registration_owns_setup(prepared.key) { self.registration_prepared(prepared, now)?; }
                            else { self.native_prepared(prepared, now).await?; }
                        },
                        transport::Input::SetupFinished { key, result } => {
                            if self.registration_owns_setup(key) { self.registration_setup_finished(key, result); }
                            else { self.native_setup_finished(key, result).await?; }
                        },
                    }
                }
                notice = self.notices.recv() => match notice {
                    Some(MediaNotice::Answer { key }) => {
                        if let Some(pending) = self.records.get_mut(calls::WEBSOCKET, &key) { pending.answered = true; }
                        else { self.notify(Signal::Milestone { key, milestone: Milestone::Answered }).await?; }
                    },
                    Some(MediaNotice::DtmfFinished { key, token }) => self.notify(Signal::DtmfFinished { key, token }).await?,
                    Some(MediaNotice::Dtmf { key, tone }) => self.notify(Signal::DtmfReceived { key, digit: tone.digit, duration_ms: tone.duration_ms }).await?,
                    Some(MediaNotice::Connected { key }) => {
                        if let Some(pending) = self.records.get_mut(calls::STREAM, &key) { pending.received = true; }
                        else if let Some(pending) = self.records.get_mut(calls::WEBSOCKET, &key) { pending.received = true; }
                        else { self.notify(Signal::Milestone { key, milestone: Milestone::MediaConnected }).await?; }
                    },
                    Some(MediaNotice::Released { key }) => self.notify(Signal::MediaReleased { key }).await?,
                    Some(MediaNotice::Stopped { key, result }) => {
                        if let Some(pending) = self.records.remove(calls::WEBSOCKET, &key) {
                            pending.cancel.send_replace(true);
                            self.notify(Signal::WebSocketAdmitted { key: key.clone(), result: Err(ControlError::Adapter("WebSocket ended during admission".into())) }).await?;
                        }
                        if let Some(pending) = self.records.remove(calls::STREAM, &key) {
                            pending.cancel.send_replace(true);
                            self.notify(Signal::AudioSocketAdmitted { key: key.clone(), result: Err(ControlError::Adapter("AudioSocket ended during admission".into())) }).await?;
                        }
                        self.records.remove(calls::EXTERNAL, &key);
                        if let Err(error) = result { tracing::warn!(channel = %key.id.as_str(), generation = key.generation, %error, "media stopped"); }
                        self.notify(Signal::Terminated { key, cause: 16 }).await?;
                    }
                    Some(MediaNotice::Attached { key, serial, result }) => {
                        let now = clock.now_ms()?;
                        self.completed(key, Outcome::Attached(serial, result), now).await?;
                    },
                    Some(MediaNotice::DirectionApplied { key, serial, result }) => {
                        let now = clock.now_ms()?;
                        self.completed(key, Outcome::Direction(serial, result), now).await?;
                    },
                    None => { if !*stop.borrow() { return Err(ControlError::Adapter("Media task stopped".into())); } break; }
                },
                room = self.media.room(), if !self.owed.is_empty() => {
                    room.map_err(failure)?;
                    self.send_owed()?;
                },
                result = self.playbacks.join_next(), if !self.playbacks.is_empty() => {
                    let completed = result.ok_or(ControlError::Capacity)?.map_err(failure)?;
                    self.playback_completed(completed).await?;
                },
                result = self.recordings.join_next(), if !self.recordings.is_empty() => {
                    let completed = result.ok_or(ControlError::Capacity)?.map_err(failure)?;
                    self.recording_completed(completed).await?;
                },
                result = self.stream_jobs.join_next(), if !self.stream_jobs.is_empty() => {
                    let completed = result.ok_or(ControlError::Capacity)?.map_err(failure)?;
                    self.audio_socket_completed(completed).await?;
                },
                result = self.websocket_jobs.join_next(), if !self.websocket_jobs.is_empty() => {
                    let completed = result.ok_or(ControlError::Capacity)?.map_err(failure)?;
                    self.websocket_completed(completed).await?;
                },
                result = self.native_jobs.join_next(), if !self.native_jobs.is_empty() => {
                    let completed = result.ok_or(ControlError::Capacity)?.map_err(failure)?;
                    let now = clock.now_ms()?;
                    self.native_completed(completed, now).await?;
                },
                result = self.registrations.completed(), if self.registrations.setup_count() > 0 => {
                    let completed = result?.ok_or(ControlError::Capacity)?;
                    let now = clock.now_ms()?;
                    self.registration_completed(completed, now)?;
                },
                () = clock.reached(timer) => {
                    let now = clock.now_ms()?;
                    if due(control_timer, now) {
                        self.control.activity.control.deadline(control_timer, now);
                    }
                    signaling_work = due(signaling_timer, now);
                    signaling_late = matches!(signaling_timer, Wake::At(at) if at != 0 && now > at);
                    let before = self.wake(now);
                    self.turn(now, clock).await?;
                    overdue.settled(before, self.wake(now), now);
                }
            }
            if signaling_work {
                self.control.activity.signaling.turn(signaling_late, drops);
            }
        }
        Ok(())
    }

    // Sends a media order behind the owed ones, and owes it while the media queue is full.
    // The server stops only when the media task stops taking orders.
    fn order(&mut self, order: Order) -> Result<(), ControlError> {
        self.send_owed()?;
        let order = if self.owed.is_empty() {
            match self.media.offer(order).map_err(failure)? {
                None => return Ok(()),
                Some(order) => order,
            }
        } else {
            order
        };
        if self.owed.len() >= OWED_MEDIA {
            return Err(ControlError::Adapter(
                "Media task stopped taking orders".into(),
            ));
        }
        self.owed.push_back(order);
        Ok(())
    }

    // Sends owed media orders in order while the media queue takes them.
    fn send_owed(&mut self) -> Result<(), ControlError> {
        while let Some(order) = self.owed.pop_front() {
            if let Some(order) = self.media.offer(order).map_err(failure)? {
                self.owed.push_front(order);
                break;
            }
        }
        Ok(())
    }

    fn release_attachment(&mut self, key: &CallKey, release: crate::media::AttachmentRelease) {
        let order = Order::Release(key.clone());
        let first = match self.owed.pop_front() {
            Some(first) => {
                self.owed.push_back(order);
                first
            }
            None => order,
        };
        release.send(first);
    }

    // Applies the effects of the call decisions, including the effects that applying them causes.
    async fn apply_effects(&mut self, now: u64) -> Result<(), ControlError> {
        while let Some(effect) = self.control.take_effect() {
            self.effect(effect, now).await?;
        }
        Ok(())
    }

    pub async fn run(mut self, mut stop: watch::Receiver<bool>) -> Result<(), ControlError> {
        let clock = self.controller.clock();
        let result = self.serve(&mut stop, clock).await;
        if let Err(error) = &result {
            self.control.fail(error);
        }
        // A request that waits for the call decisions now fails at once instead of at its budget.
        self.control.refuse_requests();
        // Signaling ends every call first, so that a settings loader that control waits for holds no call.
        let signaling = tokio::time::timeout(SIGNALING_CLEANUP, self.finish_signaling(clock))
            .await
            .unwrap_or_else(|elapsed| Err(failure(format!("signaling cleanup: {elapsed}"))));
        let cleanup = cleanup::combine(signaling, self.control.close().await);
        match (result, cleanup) {
            (Ok(()), Ok(())) => Ok(()),
            (Err(error), Ok(())) | (Ok(()), Err(error)) => Err(error),
            (Err(primary), Err(cleanup)) => Err(ControlError::Adapter(format!(
                "{primary}; signaling cleanup failed: {cleanup}"
            ))),
        }
    }

    async fn finish_signaling(&mut self, clock: Clock) -> Result<(), ControlError> {
        let now = clock.now_ms()?;
        // The media task stops with the server, so owed orders get one more offer and then end.
        if let Err(error) = self.send_owed() {
            tracing::debug!(%error, "media task stopped before the owed orders");
        }
        if !self.owed.is_empty() {
            tracing::debug!(
                owed = self.owed.len(),
                "owed media orders end with the media task"
            );
            self.owed.clear();
        }
        let mut cleanup = self.finish_registrations().await;
        cleanup = cleanup::combine(cleanup, self.close_refer_routes(now));
        cleanup = cleanup::combine(cleanup, self.finish_native().await);
        cleanup = cleanup::combine(cleanup, self.finish_streams().await);
        cleanup = cleanup::combine(cleanup, self.finish_websockets().await);
        for (key, call) in self.records.drain(calls::ACTIVE) {
            let listener = call.listener;
            drop(call);
            match self.terminate(listener, &key, now) {
                Ok(output) => {
                    if let Err(error) = self.transmit(listener, output.datagrams).await {
                        tracing::error!(%error, "signaling cleanup failed");
                        cleanup = cleanup::combine(cleanup, Err(error));
                    }
                }
                Err(error) => {
                    tracing::error!(%error, "dialog cleanup failed");
                    cleanup = cleanup::combine(cleanup, Err(failure(error)));
                }
            }
        }
        self.playbacks.abort_all();
        while let Some(result) = self.playbacks.join_next().await {
            match result {
                Ok((owner, token, Err(error))) => {
                    tracing::warn!(?owner, ?token, %error, "playback failed before shutdown")
                }
                Ok((_, _, Ok(()))) => {}
                Err(error) if error.is_cancelled() => {
                    tracing::debug!(%error, "playback cancelled during shutdown")
                }
                Err(error) => {
                    tracing::error!(%error, "playback task failed during shutdown");
                    cleanup = cleanup::combine(cleanup, Err(failure(error)));
                }
            }
        }
        if let Err(error) = self.finish_recordings().await {
            tracing::error!(%error, "recording shutdown failed");
            cleanup = cleanup::combine(cleanup, Err(error));
        }
        if let Err(error) = self.network.close().await {
            tracing::error!(%error, "signaling stream shutdown failed");
            cleanup = cleanup::combine(cleanup, Err(error));
        }
        cleanup
    }
}
