//! predict our character locally from snapshots we actually received.
//! this only changes a detached prediction. it does not edit the received world
//! or send packets, and a prediction is not proof the server accepted anything.
//! collision support is the aabb ground sweep in `rove_client_core::physics`.

use std::{collections::HashMap, fmt, hash::{Hash, Hasher}, sync::Arc};

use crate::{
    physics_properties as received,
    session_integrity::{PhysicsIntegrityCheck, SessionIntegrity},
};
use rove_client_core::{
    physics::{Aabb, BodyState, PhysicsError, PhysicsStepper},
    session::SessionRecord,
    world::{ReadOnlyNode, WorldView},
};

const MAX_DELTA_SECONDS: f64 = 0.25;
pub(crate) const MAX_WALK_SPEED: f64 = 10_000.0;
pub(crate) const MAX_LOCAL_GRAVITY: f64 = 1_000_000.0;
#[path = "prediction_gravity.rs"]
mod prediction_gravity;
#[path = "prediction_move_target.rs"]
mod prediction_move_target;
const DEFAULT_WORLD_BOUNDS: [f32; 6] = [-1.0e6, -1.0e6, -1.0e6, 1.0e6, 1.0e6, 1.0e6];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EvidenceSource {
    ServerReplication,
    VerifiedConstructorDefault,
    LocalDefault,
    LocalPrediction,
    Unknown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ReceivedFlag {
    pub value: bool,
    pub source: EvidenceSource,
}

/// Identifies one binding of the local player, Character, root part and world.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnBinding {
    pub world_generation: u64,
    pub user_id: u64,
    pub character_id: u64,
    pub root_part_id: u64,
}

/// The evidence required before local prediction may advance.
///
/// The caller must build this from received state. A local default or guessed
/// owner value cannot satisfy the gate.
/// NetworkOwnerV3 value reserved for the server.
#[allow(dead_code)]
const SERVER_NETWORK_OWNER: u64 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct OwnCharacterEvidence {
    pub binding: OwnBinding,
    pub own_player_confirmed: bool,
    pub character_model_confirmed: bool,
    pub humanoid_confirmed: bool,
    pub root_part_confirmed: bool,
    pub root_in_workspace_confirmed: bool,
    pub assembly_root_confirmed: bool,
    pub streaming_region_confirmed: bool,
    pub anchored: Option<ReceivedFlag>,
    pub network_owner_scope: Option<u64>,
    /// Session-local network id of the server (owner of Terrain).
    pub server_owner_id: Option<u64>,
    pub client_scope: Option<u64>,
    pub ownership_granted: Option<ReceivedFlag>,
    pub server_authority_mode: Option<ReceivedFlag>,
}

impl OwnCharacterEvidence {
    fn eligible(self) -> bool {
        self.own_player_confirmed
            && self.character_model_confirmed
            && self.humanoid_confirmed
            && self.root_part_confirmed
            && self.root_in_workspace_confirmed
            && self.assembly_root_confirmed
            && self.streaming_region_confirmed
            && matches!(
                self.anchored,
                Some(ReceivedFlag {
                    value: false,
                    source: EvidenceSource::ServerReplication
                        | EvidenceSource::VerifiedConstructorDefault
                })
            )
            && matches!(
                self.ownership_granted,
                Some(ReceivedFlag {
                    value: true,
                    source: EvidenceSource::ServerReplication
                })
            )
            && self.network_owner_scope.is_some_and(|owner| match self.server_owner_id {
                // Live worlds expose the server's id via Terrain: any other
                // owner is a client, and one of them is us.
                Some(server) => owner != server,
                // Without that hint (fixtures) fall back to the scope id.
                None => Some(owner) == self.client_scope,
            })
            && !matches!(
                self.server_authority_mode,
                Some(ReceivedFlag {
                    value: true,
                    source: EvidenceSource::ServerReplication
                })
            )
    }
}

/// Physics values and collision geometry detached from the received world.
#[derive(Clone, Debug, PartialEq)]
pub struct ReceivedPhysicsSnapshot {
    pub evidence: OwnCharacterEvidence,
    pub revision: u64,
    pub received_at_monotonic: f64,
    pub body: BodyState,
    pub gravity: f64,
    pub walk_speed: f64,
    pub surfaces: Vec<Aabb>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct MovementIntent {
    /// World-space input; Y is ignored and X/Z strength is capped at one.
    pub direction: [f64; 3],
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PredictionFrame {
    pub binding: OwnBinding,
    pub based_on_received_revision: u64,
    pub position: [f64; 3],
    pub rotation: [f64; 9],
    pub velocity: [f64; 3],
    pub grounded: bool,
    pub fixed_steps: usize,
    pub simulated_seconds: f64,
    pub dropped_seconds: f64,
    pub ground_contacts: usize,
    /// Always false: only a new received snapshot can establish server state.
    pub server_acceptance_confirmed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LivePhysicsError {
    MissingOrUntrustedAuthorityEvidence,
    Invalidated,
    InvalidSnapshot,
    StaleSnapshot,
    BindingChanged,
    InvalidTime,
    InvalidIntent,
    InvalidWalkSpeed,
    InvalidPhysics,
}

impl fmt::Display for LivePhysicsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::MissingOrUntrustedAuthorityEvidence => {
                "received own-character authority evidence is incomplete"
            }
            Self::Invalidated => "prediction binding has been invalidated and must be reseeded",
            Self::InvalidSnapshot => "received physics snapshot contains invalid values",
            Self::StaleSnapshot => "received physics snapshot revision or time is stale",
            Self::BindingChanged => "own-character binding changed; prediction must be reseeded",
            Self::InvalidTime => "monotonic frame time or delta is invalid",
            Self::InvalidIntent => "movement intent must be finite and bounded",
            Self::InvalidWalkSpeed => "received walk speed is outside supported bounds",
            Self::InvalidPhysics => "local physics step failed",
        })
    }
}

impl std::error::Error for LivePhysicsError {}

#[derive(Clone, Debug)]
struct PhysicsJobStatistics {
    smoothing: f64,
    world_bounds: [f32; 6],
    last_completion: Option<f64>,
    completed_jobs: u64,
    samples: u64,
    last_interval: Option<f64>,
    mean_interval: Option<f64>,
    variance: f64,
}

impl Default for PhysicsJobStatistics {
    fn default() -> Self {
        Self {
            smoothing: 0.05,
            world_bounds: DEFAULT_WORLD_BOUNDS,
            last_completion: None,
            completed_jobs: 0,
            samples: 0,
            last_interval: None,
            mean_interval: None,
            variance: 0.0,
        }
    }
}

impl PhysicsJobStatistics {
    fn completed(&mut self, now: f64, integrity: Option<&SessionIntegrity>) {
        if let Some(integrity) = integrity {
            integrity.observe_physics_comparison(
                PhysicsIntegrityCheck::Smoothing,
                (0.049..=0.051).contains(&self.smoothing),
            );
            integrity.observe_physics_comparison(
                PhysicsIntegrityCheck::WorldBounds,
                native_world_bounds_match(self.world_bounds),
            );
        }
        if let Some(last) = self.last_completion {
            let interval = now - last;
            let mean = self.mean_interval.map_or(interval, |mean| {
                self.smoothing * interval + (1.0 - self.smoothing) * mean
            });
            self.variance =
                (interval - mean).powi(2) * self.smoothing + (1.0 - self.smoothing) * self.variance;
            self.mean_interval = Some(mean);
            self.last_interval = Some(interval);
            self.samples = self.samples.saturating_add(1);
        }
        self.last_completion = Some(now);
        self.completed_jobs = self.completed_jobs.saturating_add(1);
    }

    fn report(&self) -> serde_json::Value {
        serde_json::json!({
            "source":"local_physics_job_completions",
            "completed_jobs":self.completed_jobs,
            "interval_samples":self.samples,
            "smoothing_coefficient":self.smoothing,
            "world_bounds":self.world_bounds,
            "last_interval_seconds":self.last_interval,
            "mean_interval_seconds":self.mean_interval,
            "interval_variance_seconds_squared":self.variance
        })
    }
}

fn native_world_bounds_match(bounds: [f32; 6]) -> bool {
    bounds[0] <= -950_000.0
        && bounds[1] <= -960_000.0
        && bounds[2] <= -970_000.0
        && bounds[3] >= 960_000.0
        && bounds[4] >= 970_000.0
}

#[derive(Clone, Debug)]
struct PhysicsJobScheduler {
    configured_interval_enabled: bool,
    configured_interval_seconds: f64,
    deadline_us: Option<u64>,
    last_clock_us: Option<u64>,
    admitted_jobs: u64,
    skipped_intervals: u64,
}

impl Default for PhysicsJobScheduler {
    fn default() -> Self {
        Self {
            configured_interval_enabled: true,
            configured_interval_seconds: 1.0 / 60.0,
            deadline_us: None,
            last_clock_us: None,
            admitted_jobs: 0,
            skipped_intervals: 0,
        }
    }
}

impl PhysicsJobScheduler {
    fn admit(
        &mut self,
        now: f64,
        integrity: Option<&SessionIntegrity>,
    ) -> Result<bool, LivePhysicsError> {
        if !now.is_finite() || !(0.0..2.0f64.powi(44)).contains(&now) {
            return Err(LivePhysicsError::InvalidTime);
        }
        let now_us = (now * 1_000_000.0) as u64;
        if self.last_clock_us.is_some_and(|last| now_us < last) {
            return Err(LivePhysicsError::InvalidTime);
        }
        self.last_clock_us = Some(now_us);
        let deadline = *self.deadline_us.get_or_insert(now_us);
        if now_us < deadline {
            return Ok(false);
        }
        let interval = if self.configured_interval_enabled {
            self.configured_interval_seconds
        } else {
            1.0 / 240.0
        };
        let interval_us = interval * 1_000_000.0;
        let missed = ((now_us - deadline) as f64 / interval_us) as u64;
        self.deadline_us = Some(deadline + (interval_us * (missed + 1) as f64) as u64);
        self.skipped_intervals = self.skipped_intervals.saturating_add(missed);
        self.admitted_jobs = self.admitted_jobs.saturating_add(1);
        if let Some(integrity) = integrity {
            integrity.observe_physics_comparison(
                PhysicsIntegrityCheck::Scheduler,
                self.configured_interval_enabled,
            );
        }
        Ok(true)
    }

    fn report(&self) -> serde_json::Value {
        serde_json::json!({
            "source":"local_realtime_physics_job_scheduler",
            "configured_interval_enabled":self.configured_interval_enabled,
            "configured_interval_seconds":self.configured_interval_seconds,
            "effective_interval_seconds":if self.configured_interval_enabled {self.configured_interval_seconds} else {1.0/240.0},
            "admitted_jobs":self.admitted_jobs,
            "skipped_intervals":self.skipped_intervals
        })
    }
}

const NEARBY_COLLIDER_THRESHOLD: usize = 32;
const NEARBY_COLLIDER_WINDOW_PADDING: f64 = 64.0;

/// Predicts the received local character in memory; no transport is attached.
#[derive(Clone, Debug)]
pub struct LivePhysicsSimulator {
    binding: OwnBinding,
    received_revision: u64,
    received_at_monotonic: f64,
    state: BodyState,
    rotation: [f64; 9],
    free_motion: bool,
    flying: bool,
    active_state: Option<u8>,
    mover_velocity: Option<[f64; 3]>,
    state_enabled: u32,
    velocity_pending: bool,
    gravity: f64,
    walk_speed: f64,
    surfaces: Arc<[Aabb]>,
    nearby_surfaces: Vec<Aabb>,
    nearby_window_xz: Option<[f64; 4]>,
    stepper: PhysicsStepper,
    integrity: Option<SessionIntegrity>,
    job_statistics: PhysicsJobStatistics,
    job_scheduler: PhysicsJobScheduler,
    last_call_at: Option<f64>,
    last_frame_at: Option<f64>,
    invalidated: bool,
}

impl LivePhysicsSimulator {
    /// Construct from an actual received own-character snapshot.
    pub fn from_received(snapshot: ReceivedPhysicsSnapshot) -> Result<Self, LivePhysicsError> {
        validate_snapshot_parts(
            &snapshot.body,
            snapshot.received_at_monotonic,
            snapshot.gravity,
            snapshot.walk_speed,
            snapshot.surfaces.len(),
        )?;
        let surfaces: Arc<[Aabb]> = snapshot.surfaces.into();
        Self::from_received_arc(
            snapshot.evidence,
            snapshot.revision,
            snapshot.received_at_monotonic,
            snapshot.body,
            snapshot.gravity,
            snapshot.walk_speed,
            surfaces,
        )
    }

    fn from_received_arc(
        evidence: OwnCharacterEvidence,
        revision: u64,
        received_at_monotonic: f64,
        body: BodyState,
        gravity: f64,
        walk_speed: f64,
        surfaces: Arc<[Aabb]>,
    ) -> Result<Self, LivePhysicsError> {
        validate_snapshot_parts(
            &body,
            received_at_monotonic,
            gravity,
            walk_speed,
            surfaces.len(),
        )?;
        if !evidence.eligible() {
            return Err(LivePhysicsError::MissingOrUntrustedAuthorityEvidence);
        }
        let stepper =
            PhysicsStepper::new(gravity, 512.0, 1.0 / 240.0, 64).map_err(map_physics_error)?;
        Ok(Self {
            binding: evidence.binding,
            received_revision: revision,
            received_at_monotonic,
            state: body,
            rotation: crate::physics_sender::IDENTITY,
            free_motion: false,
            flying: false,
            active_state: None,
            mover_velocity: None,
            state_enabled: u32::MAX,
            velocity_pending: false,
            gravity,
            walk_speed,
            surfaces,
            nearby_surfaces: Vec::new(),
            nearby_window_xz: None,
            stepper,
            integrity: None,
            job_statistics: PhysicsJobStatistics::default(),
            job_scheduler: PhysicsJobScheduler::default(),
            last_call_at: None,
            last_frame_at: None,
            invalidated: false,
        })
    }

    pub fn set_integrity(&mut self, observer: SessionIntegrity) {
        self.integrity = Some(observer);
    }

    fn set_surfaces(&mut self, surfaces: Arc<[Aabb]>) {
        if !Arc::ptr_eq(&self.surfaces, &surfaces) {
            self.surfaces = surfaces;
            self.nearby_window_xz = None;
            if self.surfaces.len() <= NEARBY_COLLIDER_THRESHOLD {
                self.nearby_surfaces = Vec::new();
            }
        }
    }

    fn surfaces_for_xz(&mut self, x_lo: f64, x_hi: f64, z_lo: f64, z_hi: f64) -> &[Aabb] {
        if self.surfaces.len() <= NEARBY_COLLIDER_THRESHOLD
            || ![x_lo, x_hi, z_lo, z_hi].into_iter().all(f64::is_finite)
        {
            return &self.surfaces;
        }
        let covered = self.nearby_window_xz.is_some_and(|w| {
            x_lo >= w[0] && x_hi <= w[1] && z_lo >= w[2] && z_hi <= w[3]
        });
        if !covered {
            let window = [
                x_lo - NEARBY_COLLIDER_WINDOW_PADDING,
                x_hi + NEARBY_COLLIDER_WINDOW_PADDING,
                z_lo - NEARBY_COLLIDER_WINDOW_PADDING,
                z_hi + NEARBY_COLLIDER_WINDOW_PADDING,
            ];
            if ![window[0], window[1], window[2], window[3]]
                .into_iter()
                .all(f64::is_finite)
            {
                return &self.surfaces;
            }
            self.nearby_surfaces.clear();
            for surface in self.surfaces.iter() {
                if surface.maximum[0] > window[0]
                    && surface.minimum[0] < window[1]
                    && surface.maximum[2] > window[2]
                    && surface.minimum[2] < window[3]
                {
                    self.nearby_surfaces.push(*surface);
                }
            }
            if self.nearby_surfaces.capacity() > self.nearby_surfaces.len().saturating_mul(4).max(64)
            {
                self.nearby_surfaces.shrink_to_fit();
            }
            self.nearby_window_xz = Some(window);
        }
        &self.nearby_surfaces
    }

    /// Reconcile only a newer received pose with the same own-character binding.
    /// Callers must recreate the simulator after a player/Character/root/world change.
    pub fn reconcile_received(
        &mut self,
        snapshot: ReceivedPhysicsSnapshot,
    ) -> Result<(), LivePhysicsError> {
        validate_snapshot_parts(
            &snapshot.body,
            snapshot.received_at_monotonic,
            snapshot.gravity,
            snapshot.walk_speed,
            snapshot.surfaces.len(),
        )?;
        let surfaces: Arc<[Aabb]> = snapshot.surfaces.into();
        self.reconcile_received_arc(
            snapshot.evidence,
            snapshot.revision,
            snapshot.received_at_monotonic,
            snapshot.body,
            snapshot.gravity,
            snapshot.walk_speed,
            surfaces,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn reconcile_received_arc(
        &mut self,
        evidence: OwnCharacterEvidence,
        revision: u64,
        received_at_monotonic: f64,
        body: BodyState,
        gravity: f64,
        walk_speed: f64,
        surfaces: Arc<[Aabb]>,
    ) -> Result<(), LivePhysicsError> {
        validate_snapshot_parts(
            &body,
            received_at_monotonic,
            gravity,
            walk_speed,
            surfaces.len(),
        )?;
        if !evidence.eligible() {
            self.invalidated = true;
            self.mover_velocity = None;
            return Err(LivePhysicsError::MissingOrUntrustedAuthorityEvidence);
        }
        if evidence.binding != self.binding {
            self.invalidated = true;
            self.mover_velocity = None;
            return Err(LivePhysicsError::BindingChanged);
        }
        if revision <= self.received_revision
            || received_at_monotonic < self.received_at_monotonic
        {
            return Err(LivePhysicsError::StaleSnapshot);
        }
        self.received_revision = revision;
        self.received_at_monotonic = received_at_monotonic;
        self.state = body;
        self.velocity_pending = false;
        self.gravity = gravity;
        self.walk_speed = walk_speed;
        self.set_surfaces(surfaces);
        self.stepper =
            PhysicsStepper::new(gravity, 512.0, 1.0 / 240.0, 64).map_err(map_physics_error)?;
        self.last_call_at = None;
        self.last_frame_at = None;
        Ok(())
    }

    /// Advance a bounded local prediction using elapsed monotonic time.
    pub fn advance(
        &mut self,
        now_monotonic: f64,
        intent: MovementIntent,
    ) -> Result<PredictionFrame, LivePhysicsError> {
        self.advance_with_policy(now_monotonic, intent, false)
    }

    fn advance_with_policy(
        &mut self,
        now_monotonic: f64,
        intent: MovementIntent,
        cap_late_frame: bool,
    ) -> Result<PredictionFrame, LivePhysicsError> {
        if self.invalidated {
            return Err(LivePhysicsError::Invalidated);
        }
        if !now_monotonic.is_finite()
            || now_monotonic < self.received_at_monotonic
            || self.last_call_at.is_some_and(|last| now_monotonic <= last)
        {
            return Err(LivePhysicsError::InvalidTime);
        }
        let delta = self.last_frame_at.map_or(0.0, |last| now_monotonic - last);
        if delta > MAX_DELTA_SECONDS && !cap_late_frame {
            return Err(LivePhysicsError::InvalidTime);
        }
        let capped_delta = delta.min(MAX_DELTA_SECONDS);
        if !intent
            .direction
            .iter()
            .all(|v| v.is_finite() && v.abs() < 1.0e9)
        {
            return Err(LivePhysicsError::InvalidIntent);
        }
        let admitted = self
            .job_scheduler
            .admit(now_monotonic, self.integrity.as_ref())?;
        if !admitted {
            self.last_call_at = Some(now_monotonic);
            return Ok(self.current_frame());
        }
        if let Some(integrity) = self.integrity.as_ref() {
            integrity.observe_physics_comparison(
                PhysicsIntegrityCheck::Gravity,
                self.stepper.gravity == self.gravity,
            );
        }
        let horizontal = crate::movement_math::horizontal_input(intent.direction);
        let mut next_state = self.state;
        if let Some(mv) = self.mover_velocity {
            next_state.velocity = mv;
            if mv[1] > 0.0 {
                next_state.grounded = false;
            }
        } else if !self.free_motion && !self.velocity_pending {
            next_state.velocity[0] = horizontal[0] * self.walk_speed;
            next_state.velocity[2] = horizontal[2] * self.walk_speed;
        }
        if self.flying {
            next_state.grounded = false;
        }
        let max_time = (self.stepper.max_catch_up_steps as f64) * self.stepper.step_seconds;
        let dx = next_state.velocity[0] * max_time;
        let dz = next_state.velocity[2] * max_time;
        let x_lo = next_state.center[0].min(next_state.center[0] + dx) - next_state.half_size[0] - 1e-3;
        let x_hi = next_state.center[0].max(next_state.center[0] + dx) + next_state.half_size[0] + 1e-3;
        let z_lo = next_state.center[2].min(next_state.center[2] + dz) - next_state.half_size[2] - 1e-3;
        let z_hi = next_state.center[2].max(next_state.center[2] + dz) + next_state.half_size[2] + 1e-3;
        let suppress_gravity = self.flying || self.mover_velocity.is_some();
        let saved_gravity = self.stepper.gravity;
        if suppress_gravity {
            self.stepper.gravity = 0.0;
        }
        let step_result = if self.surfaces.len() <= NEARBY_COLLIDER_THRESHOLD
            || ![x_lo, x_hi, z_lo, z_hi].into_iter().all(f64::is_finite)
        {
            self.stepper.step(&mut next_state, capped_delta, &self.surfaces)
        } else {
            let _ = self.surfaces_for_xz(x_lo, x_hi, z_lo, z_hi);
            self.stepper
                .step(&mut next_state, capped_delta, &self.nearby_surfaces)
        };
        self.stepper.gravity = saved_gravity;
        let report = step_result.map_err(map_physics_error)?;
        self.state = next_state;
        if report.fixed_steps > 0 { self.velocity_pending=false; }
        self.job_statistics
            .completed(now_monotonic, self.integrity.as_ref());
        self.last_call_at = Some(now_monotonic);
        self.last_frame_at = Some(now_monotonic);
        let mut frame = self.current_frame();
        frame.fixed_steps = report.fixed_steps;
        frame.simulated_seconds = report.simulated_seconds;
        frame.dropped_seconds = report.dropped_seconds + delta - capped_delta;
        frame.ground_contacts = report.contacts;
        Ok(frame)
    }

    pub fn apply_jump(&mut self, speed: f64) -> Result<bool, LivePhysicsError> {
        if self.invalidated {
            return Err(LivePhysicsError::Invalidated);
        }
        if !speed.is_finite() || speed <= 0.0 || speed > 100_000.0 {
            return Err(LivePhysicsError::InvalidIntent);
        }
        if !self.state.grounded {
            // Spawning and brief free-fall leave the body a few studs above
            // the floor. Accept a jump that is close to a support surface by
            // settling onto it first; far-away bodies and bodies still rising
            // (double jump) reject.
            if self.state.velocity[1] > 0.0 {
                return Ok(false);
            }
            let foot = self.state.center[1] - self.state.half_size[1];
            let x_lo = self.state.center[0] - self.state.half_size[0] - 1e-3;
            let x_hi = self.state.center[0] + self.state.half_size[0] + 1e-3;
            let z_lo = self.state.center[2] - self.state.half_size[2] - 1e-3;
            let z_hi = self.state.center[2] + self.state.half_size[2] + 1e-3;
            let center = self.state.center;
            let half_size = self.state.half_size;
            let candidates = self.surfaces_for_xz(x_lo, x_hi, z_lo, z_hi);
            let mut best: Option<f64> = None;
            for surface in candidates {
                let gap = foot - surface.maximum[1];
                if !(0.0..=2.5).contains(&gap) {
                    continue;
                }
                let overlaps = (0..3).step_by(2).all(|axis| {
                    center[axis] + half_size[axis] > surface.minimum[axis]
                        && center[axis] - half_size[axis] < surface.maximum[axis]
                });
                if overlaps && best.is_none_or(|value| gap < value) {
                    best = Some(gap);
                }
            }
            match best {
                Some(_) => self.state.grounded = true,
                None => return Ok(false),
            }
        }
        self.state.velocity[1] = speed;
        self.state.grounded = false;
        Ok(true)
    }

    /// Move only the detached, already-authorized local root. A later received
    /// correction still wins. Preserve velocity, as a pivot is a transform edit.
    fn apply_pivot(&mut self, position: [f64; 3], rotation: [f64; 9], now: f64) -> Result<(), LivePhysicsError> {
        if self.invalidated { return Err(LivePhysicsError::Invalidated); }
        if position.iter().any(|v|!v.is_finite() || v.abs()>=1e9)
            || !crate::physics_sender::validate_rotation(rotation)
            || !now.is_finite() || now<0.
            || self.last_call_at.is_some_and(|last|now<last)
        { return Err(LivePhysicsError::InvalidIntent); }
        self.state.center=position;
        self.state.grounded=false;
        self.rotation=rotation;
        self.stepper=PhysicsStepper::new(self.gravity,512.,1./240.,64).map_err(map_physics_error)?;
        self.last_frame_at=Some(now);
        Ok(())
    }

    fn current_frame(&self) -> PredictionFrame {
        PredictionFrame {
            binding: self.binding,
            based_on_received_revision: self.received_revision,
            position: self.state.center,
            rotation: self.rotation,
            velocity: self.state.velocity,
            grounded: self.state.grounded,
            fixed_steps: 0,
            simulated_seconds: 0.0,
            dropped_seconds: 0.0,
            ground_contacts: 0,
            server_acceptance_confirmed: false,
        }
    }

    pub fn job_report(&self) -> serde_json::Value {
        serde_json::json!({
            "job_statistics":self.job_statistics.report(),
            "job_scheduler":self.job_scheduler.report()
        })
    }

    pub fn received_revision(&self) -> u64 {
        self.received_revision
    }

    pub fn binding(&self) -> OwnBinding {
        self.binding
    }

    pub fn position(&self) -> [f64; 3] {
        self.state.center
    }

    pub fn mover_velocity(&self) -> Option<[f64; 3]> {
        self.mover_velocity
    }

    pub fn set_mover_velocity(
        &mut self,
        velocity: Option<[f64; 3]>,
    ) -> Result<(), LivePhysicsError> {
        if self.invalidated {
            return Err(LivePhysicsError::Invalidated);
        }
        if let Some(v) = velocity {
            if v.iter().any(|c| !c.is_finite() || c.abs() > 1.0e6) {
                return Err(LivePhysicsError::InvalidIntent);
            }
            self.state.velocity = v;
            if v[1] > 0.0 {
                self.state.grounded = false;
            }
        }
        self.mover_velocity = velocity;
        Ok(())
    }

    fn apply_humanoid_state(&mut self, state: u64) {
        self.flying = state == 6;
        self.free_motion = matches!(state, 6 | 16);
        self.active_state = match state {
            0 | 1 | 4 | 6 | 12 | 13 | 14 | 15 | 16 | 18 => Some(state as u8),
            _ => None,
        };
        if self.flying {
            self.state.grounded = false;
            if self.state.velocity[1] < 0.0
                && !self.velocity_pending
                && self.mover_velocity.is_none()
            {
                self.state.velocity[1] = 0.0;
            }
        }
    }
}

struct StackInstanceKey {
    buf: [u8; 24],
    len: u8,
}

impl StackInstanceKey {
    fn new(key: u64) -> Self {
        use std::io::Write as _;
        let mut buf = [0u8; 24];
        let mut cursor = &mut buf[..];
        let _ = write!(cursor, "{}:{}", key >> 32, key as u32);
        let len = (24 - cursor.len()) as u8;
        Self { buf, len }
    }

    fn as_str(&self) -> &str {
        std::str::from_utf8(&self.buf[..self.len as usize]).expect("ascii instance key")
    }
}

fn hash_class_parents(parents: &HashMap<String, String>) -> u64 {
    let mut sum = parents.len() as u64;
    for (child, parent) in parents {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        child.hash(&mut h);
        parent.hash(&mut h);
        sum = sum.wrapping_add(h.finish().rotate_left(7));
    }
    sum
}

fn received_reference(value: Option<serde_json::Value>) -> Option<String> {
    value?.get("$ref")?.as_str().map(str::to_owned)
}

fn received_vector_ref(value: Option<&serde_json::Value>) -> Option<[f64; 3]> {
    let value = value?;
    let values = value.get("$vector3").unwrap_or(value).as_array()?;
    if values.len() != 3 {
        return None;
    }
    let mut result = [0.0; 3];
    for (output, value) in result.iter_mut().zip(values) {
        *output = value.as_f64().filter(|value| value.is_finite())?;
    }
    Some(result)
}

fn received_vector(value: Option<serde_json::Value>) -> Option<[f64; 3]> {
    received_vector_ref(value.as_ref())
}

fn received_instance_key(id: &str) -> Option<u64> {
    let (scope, index) = id.split_once(':')?;
    Some((scope.parse::<u64>().ok()? << 32) | index.parse::<u64>().ok()?)
}

fn read_node_frame(node: &ReadOnlyNode) -> Option<serde_json::Value> {
    let cf = node.property("CFrame");
    let pv = node.property("ReplicationPV");
    let accept = |v: serde_json::Value| -> Option<serde_json::Value> {
        let has_pos = received_vector_ref(v.get("$cframe").unwrap_or(&v).get("position")).is_some();
        if !has_pos {
            return None;
        }
        Some(match v {
            serde_json::Value::Object(mut map) => map
                .remove("$cframe")
                .unwrap_or(serde_json::Value::Object(map)),
            other => other,
        })
    };
    match (cf, pv) {
        (Some(cf), None) => accept(cf),
        (None, Some(pv)) => accept(pv),
        (None, None) => None,
        (Some(cf), Some(pv)) => {
            let rev = |key| node.metadata_u64("property_revisions", key).unwrap_or(0);
            if rev("CFrame") > rev("ReplicationPV") {
                accept(cf).or_else(|| accept(pv))
            } else {
                accept(pv).or_else(|| accept(cf))
            }
        }
    }
}

fn read_node_bool_with_default(view: &WorldView, node: &ReadOnlyNode, key: &str) -> Option<bool> {
    if node.has_property(key) {
        return node.property_bool(key);
    }
    received::property(view, node.id(), key).and_then(|v| v.as_bool())
}

fn read_node_vec3_with_default(
    view: &WorldView,
    node: &ReadOnlyNode,
    key: &str,
) -> Option<[f64; 3]> {
    if let Some(v) = node.property_vec3(key).filter(|v| v.iter().all(|n| n.is_finite())) {
        return Some(v);
    }
    if node.has_property(key) {
        return received_vector(node.property(key));
    }
    if let Some(v) = node.property_vec3("size").filter(|v| v.iter().all(|n| n.is_finite())) {
        return Some(v);
    }
    if node.has_property("size") {
        return received_vector(node.property("size"));
    }
    received_vector(received::property(view, node.id(), key))
}

fn read_node_owner_id(node: &ReadOnlyNode) -> Option<u64> {
    node.property_f64("NetworkOwnerV3")
        .filter(|v| v.is_finite() && *v >= 0.0 && v.fract() == 0.0)
        .map(|v| v as u64)
}

fn humanoid_state_name(state: u64) -> Option<&'static str> {
    match state {
        0 => Some("FallingDown"),
        1 => Some("Ragdoll"),
        2 => Some("GettingUp"),
        3 => Some("Jumping"),
        4 => Some("Swimming"),
        5 => Some("Freefall"),
        6 => Some("Flying"),
        7 => Some("Landed"),
        8 => Some("Running"),
        10 => Some("RunningNoPhysics"),
        11 => Some("StrafingNoPhysics"),
        12 => Some("Climbing"),
        13 => Some("Seated"),
        14 => Some("PlatformStanding"),
        15 => Some("Dead"),
        16 => Some("Physics"),
        18 => Some("None"),
        _ => None,
    }
}

const ORIENT_AXES: [[f64; 3]; 6] = [
    [1.0, 0.0, 0.0],
    [0.0, 1.0, 0.0],
    [0.0, 0.0, 1.0],
    [-1.0, 0.0, 0.0],
    [0.0, -1.0, 0.0],
    [0.0, 0.0, -1.0],
];

fn basis_pair_matrix(code: usize) -> Option<[f64; 9]> {
    if code >= 36 {
        return None;
    }
    let first = ORIENT_AXES[code / 6];
    let second = ORIENT_AXES[code % 6];
    let dot = first[0] * second[0] + first[1] * second[1] + first[2] * second[2];
    if dot != 0.0 {
        return None;
    }
    let cross = [
        first[1] * second[2] - first[2] * second[1],
        first[2] * second[0] - first[0] * second[2],
        first[0] * second[1] - first[1] * second[0],
    ];
    Some([
        first[0], second[0], cross[0],
        first[1], second[1], cross[1],
        first[2], second[2], cross[2],
    ])
}

/// Decode Roblox CFrame `rotation_id` selector (`1..=36`, where `2` is identity).
fn cframe_selector_matrix(selector: u64) -> Option<[f64; 9]> {
    if !(1..=36).contains(&selector) {
        return None;
    }
    basis_pair_matrix((selector - 1) as usize)
}

/// Decode Roblox ReplicationPV compact rotation selector (`1..=24`, where `1` is identity).
fn pv_selector_matrix(selector: u64) -> Option<[f64; 9]> {
    const PAIRS: [usize; 25] = [
        0, 1, 2, 4, 5, 6, 8, 9, 11, 12, 13, 15, 16, 19, 20, 22, 23, 24, 26, 27, 29, 30, 31, 33,
        34,
    ];
    if !(1..=24).contains(&selector) {
        return None;
    }
    basis_pair_matrix(PAIRS[selector as usize])
}

fn unpack_hex_quaternion_matrix(hex_str: &str) -> Option<[f64; 9]> {
    if hex_str.len() != 12 {
        return None;
    }
    let mut bytes = [0u8; 6];
    for (i, slot) in bytes.iter_mut().enumerate() {
        *slot = u8::from_str_radix(hex_str.get(i * 2..i * 2 + 2)?, 16).ok()?;
    }
    let first = u32::from(u16::from_le_bytes([bytes[0], bytes[1]]));
    let second = u32::from_le_bytes([bytes[2], bytes[3], bytes[4], bytes[5]]);
    let omitted = (second >> 30) as usize;
    let packed = [first & 0x7fff, (second >> 15) & 0x7fff, second & 0x7fff];
    let components = [[1usize, 2, 3], [0, 2, 3], [0, 1, 3], [0, 1, 2]][omitted];
    let mut q = [0.0f64; 4];
    for (index, raw) in components.into_iter().zip(packed) {
        let signed = if raw & 0x4000 != 0 {
            (raw as i32) - 0x8000
        } else {
            raw as i32
        };
        q[index] = (f64::from(signed) / 16383.0) * std::f64::consts::FRAC_1_SQRT_2;
    }
    q[omitted] = (1.0 - q.iter().map(|v| v * v).sum::<f64>()).max(0.0).sqrt();
    let norm = q.iter().map(|v| v * v).sum::<f64>().sqrt();
    if !norm.is_finite() || norm <= 0.0 {
        return None;
    }
    for v in &mut q {
        *v /= norm;
    }
    let [x, y, z, w] = q;
    let matrix = [
        1.0 - 2.0 * (y * y + z * z),
        2.0 * (x * y - z * w),
        2.0 * (x * z + y * w),
        2.0 * (x * y + z * w),
        1.0 - 2.0 * (x * x + z * z),
        2.0 * (y * z - x * w),
        2.0 * (x * z - y * w),
        2.0 * (y * z + x * w),
        1.0 - 2.0 * (x * x + y * y),
    ];
    crate::physics_sender::validate_rotation(matrix).then_some(matrix)
}

fn parse_frame_rotation(frame: &serde_json::Value) -> Option<[f64; 9]> {
    if let Some(rot) = frame.get("rotation") {
        if let Some(r) = rot.as_array() {
            if r.len() != 9 {
                return None;
            }
            let mut matrix = [0.0; 9];
            for (to, from) in matrix.iter_mut().zip(r) {
                *to = from.as_f64()?;
            }
            return crate::physics_sender::validate_rotation(matrix).then_some(matrix);
        }
        if let Some(selector) = rot.as_u64() {
            return pv_selector_matrix(selector);
        }
        if let Some(hex_str) = rot.as_str() {
            return unpack_hex_quaternion_matrix(hex_str);
        }
        return None;
    }
    let selector = frame.get("rotation_id")?.as_u64()?;
    if selector == 0 {
        return frame
            .get("packed_rotation")
            .and_then(serde_json::Value::as_str)
            .and_then(unpack_hex_quaternion_matrix);
    }
    cframe_selector_matrix(selector)
}

fn parse_frame_rotation_for_character(frame: &serde_json::Value) -> Option<[f64; 9]> {
    parse_frame_rotation(frame)
}

fn is_character_root_class(class: Option<&str>, parents: &HashMap<String, String>) -> bool {
    let Some(mut cur) = class else {
        return false;
    };
    if matches!(cur, "Part" | "BasePart" | "MeshPart") {
        return true;
    }
    for _ in 0..64 {
        if cur == "BasePart" {
            return true;
        }
        let Some(parent) = parents.get(cur) else {
            return false;
        };
        cur = parent;
    }
    false
}

#[derive(Clone, Debug)]
struct ResolvedSnapshotParts {
    evidence: OwnCharacterEvidence,
    revision: u64,
    body: BodyState,
    gravity: f64,
    walk_speed: f64,
    surfaces: Arc<[Aabb]>,
    root_id: String,
    workspace_id: String,
    received_rotation: Option<[f64; 9]>,
    walk_speed_revision: u64,
}

/// Build a detached prediction snapshot only from properties in this received view.
pub fn received_snapshot(
    view: &WorldView,
    class_parents: &HashMap<String, String>,
    player_id: &str,
    user_id: u64,
    client_scope: u64,
    streaming_region_confirmed: bool,
    now_monotonic: f64,
) -> Option<ReceivedPhysicsSnapshot> {
    let parts = resolve_snapshot_parts(
        view,
        class_parents,
        player_id,
        user_id,
        client_scope,
        streaming_region_confirmed,
        None,
        None,
        |character, root| {
            let (surfaces, server_owner_id) =
                received_surfaces_excluding_and_terrain(view, class_parents, Some(character), Some(root));
            (surfaces.into(), server_owner_id)
        },
    )?;
    Some(ReceivedPhysicsSnapshot {
        evidence: parts.evidence,
        revision: parts.revision,
        received_at_monotonic: now_monotonic,
        body: parts.body,
        gravity: parts.gravity,
        walk_speed: parts.walk_speed,
        surfaces: parts.surfaces.as_ref().to_vec(),
    })
}

#[allow(clippy::too_many_arguments)]
fn resolve_snapshot_parts(
    view: &WorldView,
    class_parents: &HashMap<String, String>,
    player_id: &str,
    user_id: u64,
    client_scope: u64,
    streaming_region_confirmed: bool,
    humanoid_hint: Option<&str>,
    character_children: Option<&[String]>,
    resolve_colliders: impl FnOnce(&str, &str) -> (Arc<[Aabb]>, Option<u64>),
) -> Option<ResolvedSnapshotParts> {
    if view.class_name(player_id) != Some("Player")
        || view
            .get_property(player_id, "UserId")
            .and_then(|value| value.as_f64())
            != Some(user_id as f64)
    {
        return None;
    }
    let character = received_reference(view.get_property(player_id, "Character"))?;
    if view.class_name(&character) != Some("Model") {
        return None;
    }
    let mut humanoid = humanoid_hint
        .filter(|id| {
            view.class_name(id) == Some("Humanoid") && view.parent(id) == Some(character.as_str())
        })
        .map(str::to_owned);
    if humanoid.is_none() {
        if let Some(children) = character_children {
            for id in children {
                if view.class_name(id) == Some("Humanoid")
                    && view.parent(id) == Some(character.as_str())
                {
                    humanoid = Some(id.clone());
                }
            }
        } else {
            view.for_each_node(|node| {
                if node.class_name() == "Humanoid"
                    && view.parent(node.id()) == Some(character.as_str())
                {
                    humanoid = Some(node.id().to_owned());
                }
            });
        }
    }
    let humanoid = humanoid?;
    let valid_root = |id: &str| {
        is_character_root_class(view.class_name(id), class_parents)
            && view.parent(id) == Some(character.as_str())
    };
    let primary = received_reference(view.get_property(&character, "PrimaryPart"));
    let mut root = received_reference(view.get_property(&humanoid, "RootPart"))
        .filter(|id| valid_root(id))
        .or_else(|| primary.clone().filter(|id| valid_root(id)));
    if root.is_none() {
        for candidate_name in ["HumanoidRootPart", "Torso", "UpperTorso"] {
            if root.is_some() {
                break;
            }
            if let Some(children) = character_children {
                for id in children {
                    if valid_root(id) && received::name_is(view, id, candidate_name) {
                        root = Some(id.clone());
                        break;
                    }
                }
            } else {
                view.for_each_node(|node| {
                    if root.is_none()
                        && view.parent(node.id()) == Some(character.as_str())
                        && is_character_root_class(Some(node.class_name()), class_parents)
                        && received::name_is(view, node.id(), candidate_name)
                    {
                        root = Some(node.id().to_owned());
                    }
                });
            }
        }
    }
    let root = root?;
    let root_node = view.read_only_node(&root)?;
    let frame = read_node_frame(&root_node)?;
    let position = received_vector_ref(frame.get("position"))?;
    let received_rotation = parse_frame_rotation_for_character(&frame);
    let mut half_size = read_node_vec3_with_default(view, &root_node, "Size")?.map(|v| v / 2.0);
    let humanoid_node = view.read_only_node(&humanoid)?;
    if let Some(hip) = if humanoid_node.has_property("HipHeight") {
        humanoid_node.property_f64("HipHeight")
    } else {
        received::property(view, &humanoid, "HipHeight").and_then(|v| v.as_f64())
    }
    .filter(|v| v.is_finite() && *v >= 0.)
    {
        let rig = humanoid_node
            .property("RigType")
            .or_else(|| received::property(view, &humanoid, "RigType"))
            .and_then(|v| v.as_u64().or_else(|| v["$enum"]["value"].as_u64()));
        let mut leg_height = None;
        if rig == Some(0) {
            let mut visit = |id: &str| {
                if view.parent(id) == Some(character.as_str())
                    && received::name_is(view, id, "Left Leg")
                {
                    leg_height = received_vector(
                        view.get_property(id, "Size")
                            .or_else(|| view.get_property(id, "size")),
                    )
                    .map(|v| v[1]);
                }
            };
            if let Some(children) = character_children {
                for id in children {
                    visit(id);
                }
            } else {
                view.for_each_node(|node| visit(node.id()));
            }
        }
        if rig == Some(1) || leg_height.is_some() {
            half_size[1] += hip + leg_height.unwrap_or(0.);
        }
    }
    let velocity = root_node
        .property_vec3("AssemblyLinearVelocity")
        .filter(|v| v.iter().all(|n| n.is_finite()))
        .or_else(|| received_vector(root_node.property("AssemblyLinearVelocity")))
        .or_else(|| received_vector_ref(frame.get("decoded_velocities")?.get(0)))
        .unwrap_or([0.0; 3]);
    let workspace = received_workspace_id(view, &root)?.to_owned();
    let gravity =
        received::property(view, &workspace, "Gravity").and_then(|value| value.as_f64())?;
    let walk_speed = if humanoid_node.has_property("WalkSpeed") {
        humanoid_node.property_f64("WalkSpeed")?
    } else {
        received::property(view, &humanoid, "WalkSpeed").and_then(|value| value.as_f64())?
    };
    let walk_speed_revision = humanoid_node
        .metadata_u64("property_revisions", "WalkSpeed")
        .unwrap_or(0);
    let network_owner_scope = read_node_owner_id(&root_node);
    let server_authority = view
        .get_property(&workspace, "ServerAuthorityMode")
        .and_then(|value| value.as_str().map(str::to_owned))
        .map(|mode| ReceivedFlag {
            value: mode == "Server",
            source: EvidenceSource::ServerReplication,
        });
    let explicit_anchored = root_node.property("Anchored");
    let anchored = explicit_anchored
        .as_ref()
        .and_then(|v| v.as_bool())
        .map(|value| ReceivedFlag {
            value,
            source: EvidenceSource::ServerReplication,
        })
        .or_else(|| {
            if explicit_anchored.is_some() {
                return None;
            }
            received::property(view, &root, "Anchored")
                .and_then(|value| value.as_bool())
                .map(|value| ReceivedFlag {
                    value,
                    source: EvidenceSource::VerifiedConstructorDefault,
                })
        });
    let character_key = received_instance_key(&character)?;
    let root_part_key = received_instance_key(&root)?;
    let (surfaces, server_owner_id) = resolve_colliders(&character, &root);
    // Gravity keeps the body slightly above the surface while falling; accept
    // a small gap so jumps from a settled stance work. Larger XZ overlap is
    // also allowed for edge landings.
    // A body that starts embedded in geometry (spawn inside terrain) is lifted
    // to the surface top so the stepper starts supported instead of sinking.
    let mut position = position;
    for bounds in surfaces.iter() {
        let inside = (0..3).all(|axis| {
            position[axis] + half_size[axis] > bounds.minimum[axis]
                && position[axis] - half_size[axis] < bounds.maximum[axis]
        });
        if inside {
            let top = bounds.maximum[1] + half_size[1];
            if position[1] < top {
                position[1] = top;
            }
        }
    }
    let grounded = surfaces.iter().any(|bounds| {
        let gap = position[1] - half_size[1] - bounds.maximum[1];
        let overlaps = [0, 2].into_iter().all(|axis| {
            position[axis] + half_size[axis] > bounds.minimum[axis]
                && position[axis] - half_size[axis] < bounds.maximum[axis]
        });
        if !overlaps {
            return false;
        }
        // Standing on the surface, or sunk into it (spawned inside terrain).
        (gap.abs() <= 0.35 && gap >= -0.35)
            || (position[1] + half_size[1] > bounds.minimum[1]
                && position[1] - half_size[1] < bounds.maximum[1])
    });
    let raw_assembly = root_node.property("AssemblyRootPart");
    let assembly = received_reference(raw_assembly.clone());
    let raw_physics_rep = root_node.property("PhysicsRepRootPart");
    let physics_rep = received_reference(raw_physics_rep.clone());
    Some(ResolvedSnapshotParts {
        evidence: OwnCharacterEvidence {
            binding: OwnBinding {
                world_generation: client_scope,
                user_id,
                character_id: character_key,
                root_part_id: root_part_key,
            },
            own_player_confirmed: true,
            character_model_confirmed: true,
            humanoid_confirmed: true,
            root_part_confirmed: true,
            root_in_workspace_confirmed: true,
            assembly_root_confirmed: assembly.as_deref() == Some(root.as_str())
                || (raw_assembly.is_none()
                    && (raw_physics_rep.is_none()
                        || physics_rep.as_deref() == Some(root.as_str()))),
            streaming_region_confirmed,
            anchored,
            network_owner_scope,
            server_owner_id,
            client_scope: Some(client_scope),
            ownership_granted: Some(ReceivedFlag {
                value: network_owner_scope.is_some_and(|owner| match server_owner_id {
                    Some(server) => owner != server,
                    None => Some(owner) == Some(client_scope),
                }),
                source: EvidenceSource::ServerReplication,
            }),
            server_authority_mode: server_authority,
        },
        revision: view.sequence(),
        body: BodyState {
            center: position,
            velocity,
            half_size,
            grounded,
        },
        gravity,
        walk_speed,
        surfaces,
        root_id: root,
        workspace_id: workspace,
        received_rotation,
        walk_speed_revision,
    })
}

fn is_descendant_of(view: &WorldView, id: &str, ancestor: &str) -> bool {
    if id == ancestor {
        return true;
    }
    let mut current = view.parent(id);
    for _ in 0..64 {
        let Some(parent) = current else {
            return false;
        };
        if parent == ancestor {
            return true;
        }
        current = view.parent(parent);
    }
    false
}

#[allow(dead_code)]
fn received_surfaces(view: &WorldView, parents: &HashMap<String, String>) -> Vec<Aabb> {
    received_surfaces_excluding(view, parents, None, None)
}

fn received_surfaces_excluding(
    view: &WorldView,
    parents: &HashMap<String, String>,
    exclude_character: Option<&str>,
    exclude_root: Option<&str>,
) -> Vec<Aabb> {
    received_surfaces_excluding_and_terrain(view, parents, exclude_character, exclude_root).0
}

fn received_surfaces_excluding_and_terrain(
    view: &WorldView,
    parents: &HashMap<String, String>,
    exclude_character: Option<&str>,
    exclude_root: Option<&str>,
) -> (Vec<Aabb>, Option<u64>) {
    let mut surfaces = Vec::new();
    let mut terrain_owner = None;
    view.for_each_node(|node| {
        // The server's session-local network id: Terrain is always server-owned.
        if node.class_name() == "Terrain" {
            if terrain_owner.is_none() {
                terrain_owner = read_node_owner_id(&node);
            }
            if exclude_root.is_some_and(|root| node.id() == root) {
                return;
            }
            // Terrain is the ground on most places and is not a BasePart; model it
            // as one huge unrotated box so bodies land instead of falling through.
            if surfaces.len() < 65_536 {
                if let Some(size) = received_vector(
                    node.property("Size")
                        .or_else(|| received::property(view, node.id(), "Size")),
                )
                .or_else(|| Some([2048., 512., 2048.]))
                {
                    if let Ok(bounds) = Aabb::new(
                        std::array::from_fn(|i| -size[i] / 2.),
                        std::array::from_fn(|i| size[i] / 2.),
                    ) {
                        surfaces.push(bounds);
                    }
                }
            }
            return;
        }
        if exclude_root.is_some_and(|root| node.id() == root) {
            return;
        }
        let mut class = node.class_name();
        for _ in 0..64 {
            if class == "BasePart" {
                break;
            }
            let Some(parent) = parents.get(class) else {
                return;
            };
            class = parent;
        }
        if class != "BasePart"
            || surfaces.len() >= 65_536
            || read_node_bool_with_default(view, &node, "Anchored") != Some(true)
            || read_node_bool_with_default(view, &node, "CanCollide") != Some(true)
            || exclude_character.is_some_and(|char_id| {
                matches!(node.parent(), rove_client_core::world::ReadOnlyField::Value(p) if p == char_id)
                    || is_descendant_of(view, node.id(), char_id)
            })
        {
            return;
        }
        let Some(frame) = read_node_frame(&node) else {
            return;
        };
        let Some(rotation) = parse_frame_rotation(&frame) else {
            return;
        };
        let Some(position) = received_vector_ref(frame.get("position")) else {
            return;
        };
        let Some(size) = read_node_vec3_with_default(view, &node, "Size") else {
            return;
        };
        let half = [size[0] / 2.0, size[1] / 2.0, size[2] / 2.0];
        let world_half: [f64; 3] = std::array::from_fn(|i| {
            (0..3)
                .map(|j| rotation[i * 3 + j].abs() * half[j])
                .sum::<f64>()
        });
        if let Ok(bounds) = Aabb::new(
            std::array::from_fn(|i| position[i] - world_half[i]),
            std::array::from_fn(|i| position[i] + world_half[i]),
        ) {
            surfaces.push(bounds);
        }
    });
    (surfaces, terrain_owner)
}

fn received_workspace_id<'a>(view: &'a WorldView, root: &str) -> Option<&'a str> {
    let mut current = view.parent(root);
    for _ in 0..64 {
        let id = current?;
        if view.class_name(id) == Some("Workspace") { return Some(id); }
        current = view.parent(id);
    }
    None
}

pub fn received_humanoid_id(view: &WorldView, player_id: &str) -> Option<String> {
    let character = received_reference(view.get_property(player_id, "Character"))?;
    let mut result = None;
    view.for_each_node(|node| {
        if node.class_name() == "Humanoid" && view.parent(node.id()) == Some(character.as_str()) {
            result = Some(node.id().to_owned());
        }
    });
    result
}

pub(crate) fn camera_relative_direction(
    direction: [f64; 3],
    camera: Option<&serde_json::Value>,
) -> Option<[f64; 3]> {
    let rotation = camera?.get("rotation")?.as_array()?;
    if rotation.len() != 9 {
        return None;
    }
    let mut matrix = [0.0; 9];
    for (output, value) in matrix.iter_mut().zip(rotation) {
        *output = value.as_f64().filter(|value| value.is_finite())?;
    }
    for row in 0..3 {
        let values = &matrix[row * 3..row * 3 + 3];
        let length = values.iter().map(|value| value * value).sum::<f64>();
        if (length - 1.0).abs() > 0.001 {
            return None;
        }
        for other in 0..row {
            let dot = (0..3)
                .map(|column| matrix[row * 3 + column] * matrix[other * 3 + column])
                .sum::<f64>();
            if dot.abs() > 0.001 {
                return None;
            }
        }
    }
    let determinant = matrix[0] * (matrix[4] * matrix[8] - matrix[5] * matrix[7])
        - matrix[1] * (matrix[3] * matrix[8] - matrix[5] * matrix[6])
        + matrix[2] * (matrix[3] * matrix[7] - matrix[4] * matrix[6]);
    if (determinant - 1.0).abs() > 0.001 {
        return None;
    }
    // Use the camera's horizontal heading, not a foreshortened projection:
    // pitch must not turn a full stick input into a partial one. At a vertical
    // look direction, its right axis supplies a stable horizontal heading.
    let (mut cosine, mut sine) = (matrix[8], matrix[2]);
    let mut length = cosine.hypot(sine);
    if length < 1e-8 {
        (cosine, sine) = (matrix[0], -matrix[6]);
        length = cosine.hypot(sine);
    }
    if length < 1e-8 { return None; }
    cosine /= length;
    sine /= length;
    let input = crate::movement_math::horizontal_input(direction);
    Some([cosine * input[0] + sine * input[2], 0.0,
        cosine * input[2] - sine * input[0]])
}

fn jump_speed(settings: &serde_json::Value, gravity: f64) -> Option<f64> {
    let settings = settings.as_object()?;
    let boolean = |name, default| {
        settings
            .get(name)
            .map(serde_json::Value::as_bool)
            .unwrap_or(Some(default))
    };
    if boolean("PlatformStand", false)? || boolean("Sit", false)? {
        return None;
    }
    let number = |name, default| {
        settings
            .get(name)
            .map(serde_json::Value::as_f64)
            .unwrap_or(Some(default))
            .filter(|value| value.is_finite())
    };
    if number("Health", 100.0)? <= 0.0 {
        return None;
    }
    let use_power = boolean("UseJumpPower", true)?;
    let strength = if use_power {
        number("JumpPower", 50.0)?
    } else {
        number("JumpHeight", 7.2)?
    };
    if strength < 0.0 || (use_power && strength > 1000.0) {
        return None;
    }
    let speed = if use_power {
        strength
    } else {
        (2.0 * gravity * strength).sqrt()
    };
    speed.is_finite().then_some(speed)
}

#[derive(Clone, Debug)]
struct MoveToState {
    target: [f64; 3],
    part: Option<String>,
    local: Option<prediction_move_target::TargetPose>,
    started_at: f64,
    sequence: u64,
}

impl MoveToState {
    fn resolve(&self, view: &WorldView, parents: &HashMap<String, String>, workspace: &str) -> Option<[f64; 3]> {
        let Some(part) = self.part.as_deref() else { return Some(self.target); };
        if let Some(local) = self.local.as_ref().filter(|pose| !pose.received) {
            return (view.class_name(part).is_none() && local.workspace.as_deref()==Some(workspace))
                .then(|| local.resolve(self.target)).flatten();
        }
        let mut class = view.class_name(part)?;
        for _ in 0..64 {
            if class == "BasePart" { break; }
            class = parents.get(class)?;
        }
        if class != "BasePart" || received_workspace_id(view, part) != Some(workspace) {
            return None;
        }
        if let Some(local) = self.local.as_ref().filter(|pose| !pose.stale(view,part)) {
            return (local.workspace.as_deref()==Some(workspace))
                .then(|| local.resolve(self.target)).flatten();
        }
        let frame = received::frame(view, part)?;
        let position = received_vector_ref(frame.get("position"))?;
        let rotation = parse_frame_rotation(&frame)?;
        let goal = std::array::from_fn(|i| position[i]
            + (0..3).map(|j| rotation[i * 3 + j] * self.target[j]).sum::<f64>());
        goal.iter().all(|v| v.is_finite() && v.abs() < 1e9).then_some(goal)
    }
}

#[derive(Clone, Debug)]
struct CachedColliderSet {
    world_generation: u64,
    world_sequence: u64,
    world_node_count: usize,
    class_parents_hash: u64,
    character_id: u64,
    root_part_id: u64,
    player_shared_id: Arc<str>,
    surfaces: Arc<[Aabb]>,
    server_owner_id: Option<u64>,
}

#[derive(Clone, Debug)]
struct CachedWorldState {
    world_generation: u64,
    world_sequence: u64,
    world_node_count: usize,
    class_parents_hash: u64,
    user_id: u64,
    player_id: Box<str>,
    player_shared_id: Arc<str>,
    character_id: Option<Box<str>>,
    humanoid_id: Option<Box<str>>,
    snapshot_computed: bool,
    snapshot: Option<ResolvedSnapshotParts>,
}

#[derive(Debug)]
pub struct LocalPrediction {
    simulator: Option<LivePhysicsSimulator>,
    intent: MovementIntent,
    cursor: u64,
    frame: Option<PredictionFrame>,
    rejected_intents: u64,
    accepted_pivots: u64,
    camera_relative_intents: u64,
    received_state_dirty: bool,
    accepted_velocities: u64,
    accepted_state_changes: u64,
    accepted_walk_speed_writes: u64,
    walk_speed_override: Option<f64>,
    last_received_walk_speed: Option<(f64, u64)>,
    gravity_setting: prediction_gravity::GravitySetting,
    accepted_jumps: u64,
    rejected_jumps: u64,
    move_to: Option<MoveToState>,
    completed_move_to: u64,
    expired_move_to: u64,
    move_to_result: Option<(u64, bool)>,
    humanoid: Option<String>,
    last_received_pose: Option<([f64; 3], Option<[f64; 9]>, u64)>,
    last_received_velocity: Option<([f64; 3], u64)>,
    received_velocity_revision: u64,
    received_pose_revision: u64,
    observed_world_revision: u64,
    character_children: crate::character_children::CharacterChildren,
    geometry: Arc<[Aabb]>,
    cached_colliders: Option<CachedColliderSet>,
    cached_world: Option<CachedWorldState>,
    collider_builds: u64,
    fixed_steps: u64,
    simulated_seconds: f64,
    dropped_seconds: f64,
    ground_contacts: u64,
    last_reason: &'static str,
}

impl Default for LocalPrediction {
    fn default() -> Self {
        Self {
            simulator: None,
            intent: MovementIntent {
                direction: [0.0; 3],
            },
            cursor: 0,
            frame: None,
            rejected_intents: 0,
            accepted_pivots: 0,
            camera_relative_intents: 0,
            received_state_dirty: true,
            accepted_velocities: 0,
            accepted_state_changes: 0,
            accepted_walk_speed_writes: 0,
            walk_speed_override: None,
            last_received_walk_speed: None,
            gravity_setting: prediction_gravity::GravitySetting::default(),
            accepted_jumps: 0,
            rejected_jumps: 0,
            move_to: None,
            completed_move_to: 0,
            expired_move_to: 0,
            move_to_result: None,
            humanoid: None,
            last_received_pose: None,
            last_received_velocity: None,
            received_velocity_revision: 0,
            received_pose_revision: 0,
            observed_world_revision: 0,
            character_children: crate::character_children::CharacterChildren::default(),
            geometry: Arc::from([]),
            cached_colliders: None,
            cached_world: None,
            collider_builds: 0,
            fixed_steps: 0,
            simulated_seconds: 0.,
            dropped_seconds: 0.,
            ground_contacts: 0,
            last_reason: "waiting_for_received_character",
        }
    }
}

impl LocalPrediction {
    /// A repeated server pose is still a correction. Watch committed receipts
    /// for this root without expanding shared payloads or treating unrelated
    /// world updates as corrections to our local prediction.
    pub fn observe_replication(&mut self, record: &SessionRecord) {
        self.character_children.observe(record.world_sequence, record.world_delta.lifecycle_actions());
        let Some(simulator) = self.simulator.as_ref() else {
            return;
        };
        let root_key = StackInstanceKey::new(simulator.binding().root_part_id);
        let root_key = root_key.as_str();
        let Some(actions) = record.world_delta.lifecycle_actions() else {
            return;
        };
        let fresh = |action: &serde_json::Value| action["sequence"].as_u64()
            .unwrap_or(record.world_sequence)>self.observed_world_revision;
        if actions.iter().any(|action| fresh(action) && action["id"].as_str()==self.humanoid.as_deref()
            && action["fields"].get("HumanoidStateType").is_some()) {
            self.received_state_dirty=true;
        }
        let changed = actions.iter().any(|action| {
            if !fresh(action) || action["id"].as_str() != Some(root_key) {
                return false;
            }
            match action["kind"].as_str() {
                Some("create" | "remove") => true,
                Some("set") => {
                    action["fields"].get("CFrame").is_some()
                        || action["fields"].get("ReplicationPV").is_some()
                }
                _ => false,
            }
        });
        if actions.iter().any(|action| fresh(action) && action["id"].as_str()==Some(root_key)
            && action["fields"].get("AssemblyLinearVelocity").is_some()) {
            self.received_velocity_revision=self.received_velocity_revision.max(record.world_sequence);
        }
        self.observed_world_revision=self.observed_world_revision.max(record.world_sequence);
        if changed {
            self.received_pose_revision = self.received_pose_revision.max(record.world_sequence);
        }
    }

    pub fn advance(
        &mut self,
        view: &WorldView,
        class_parents: &HashMap<String, String>,
        player_id: &str,
        user_id: u64,
        client_scope: u64,
        streaming_region_confirmed: bool,
        intents: &[serde_json::Value],
        now_monotonic: f64,
    ) -> Result<Option<PredictionFrame>, LivePhysicsError> {
        if intents.len() > crate::movement_queue::BATCH_LIMIT {
            return Err(LivePhysicsError::InvalidIntent);
        }
        // Consume ordering even before a character exists; only global settings
        // survive that interval, never delayed motion for an unowned character.
        let mut cursor = self.cursor;
        for intent in intents {
            cursor = intent["sequence"].as_u64().filter(|sequence| *sequence > cursor)
                .ok_or(LivePhysicsError::InvalidIntent)?;
        }
        self.cursor = cursor;
        let can_cache = view.overlay_len() == 0;
        let player_shared_id = can_cache
            .then(|| view.read_only_node(player_id).map(|n| n.shared_id()))
            .flatten();
        let parents_hash = if player_shared_id.is_some() {
            hash_class_parents(class_parents)
        } else {
            0
        };
        let world_node_count = view.node_count();
        let world_cache_hit = player_shared_id.as_ref().is_some_and(|shared| {
            self.cached_world.as_ref().is_some_and(|cached| {
                cached.world_generation == client_scope
                    && cached.world_sequence == view.sequence()
                    && cached.world_node_count == world_node_count
                    && cached.class_parents_hash == parents_hash
                    && cached.user_id == user_id
                    && cached.player_id.as_ref() == player_id
                    && Arc::ptr_eq(&cached.player_shared_id, shared)
            })
        });
        if !world_cache_hit {
            let character = received_reference(view.get_property(player_id, "Character"));
            let humanoid = self
                .humanoid
                .as_deref()
                .filter(|id| {
                    view.class_name(id) == Some("Humanoid")
                        && character
                            .as_deref()
                            .is_some_and(|character| view.parent(id) == Some(character))
                })
                .map(str::to_owned)
                .or_else(|| received_humanoid_id(view, player_id));
            if let Some(shared) = player_shared_id.clone() {
                self.cached_world = Some(CachedWorldState {
                    world_generation: client_scope,
                    world_sequence: view.sequence(),
                    world_node_count,
                    class_parents_hash: parents_hash,
                    user_id,
                    player_id: player_id.into(),
                    player_shared_id: shared,
                    character_id: character.map(String::into_boxed_str),
                    humanoid_id: humanoid.map(String::into_boxed_str),
                    snapshot_computed: false,
                    snapshot: None,
                });
            } else {
                self.cached_world = None;
            }
        }
        let (character, humanoid) = if let Some(cached) = self.cached_world.as_ref() {
            (
                cached.character_id.as_deref().map(str::to_owned),
                cached.humanoid_id.as_deref().map(str::to_owned),
            )
        } else {
            let character = received_reference(view.get_property(player_id, "Character"));
            let humanoid = self
                .humanoid
                .as_deref()
                .filter(|id| {
                    view.class_name(id) == Some("Humanoid")
                        && character
                            .as_deref()
                            .is_some_and(|character| view.parent(id) == Some(character))
                })
                .map(str::to_owned)
                .or_else(|| received_humanoid_id(view, player_id));
            (character, humanoid)
        };
        let Some(humanoid) = humanoid else {
            self.move_to_result = None;
            self.simulator = None;
            self.frame = None;
            self.last_received_pose = None;
            self.intent = MovementIntent { direction: [0.; 3] };
            self.move_to = None;
            self.received_state_dirty = true;
            self.humanoid = None;
            self.last_reason = "waiting_for_received_character";
            self.accept_gravity_without_body(view, intents, client_scope)?;
            return Ok(None);
        };
        if self.simulator.as_ref().is_some_and(|s| {
            let expected = StackInstanceKey::new(s.binding().character_id);
            character.as_deref() != Some(expected.as_str())
        }) {
            self.intent = MovementIntent { direction: [0.; 3] };
            self.move_to = None;
            self.move_to_result = None;
        }
        if self.humanoid.as_deref() != Some(humanoid.as_str()) {
            self.move_to_result = None;
            self.walk_speed_override = None;
            self.last_received_walk_speed = None;
            self.humanoid = Some(humanoid.clone());
        }
        self.observed_world_revision = view.sequence();
        let mut pending_pivot = None;
        let mut controls = Vec::new();
        for intent in intents {
            let sequence = intent["sequence"].as_u64().unwrap();
            let kind = intent.get("kind").and_then(serde_json::Value::as_str);
            // Isolated received parts have their own authority-checked sender.
            if matches!(kind,Some("OwnedPartCFrame"|"OwnedPartStop")) { continue; }
            if kind == Some("Gravity") {
                controls.push(intent);
                continue;
            }
            if kind == Some("CancelMoveTo") {
                if intent["instance_id"].as_str() != Some(humanoid.as_str())
                    || intent["player_id"].as_str() != Some(player_id)
                    || intent["character_id"].as_str() != character.as_deref()
                    || !matches!(intent["property"].as_str(), Some("WalkToPoint" | "WalkToPart")) {
                    self.rejected_intents += 1;
                    continue;
                }
                if self.move_to.take().is_some() {
                    self.intent = MovementIntent { direction: [0.; 3] };
                }
                continue;
            }
            if kind == Some("MoveToTarget") {
                if let Some(target) = self.move_to.as_mut().filter(|target|
                    intent["instance_id"].as_str()==Some(humanoid.as_str())
                    && intent["request_sequence"].as_u64()==Some(target.sequence)
                    && intent["part_id"].as_str()==target.part.as_deref()) {
                    target.local = prediction_move_target::TargetPose::parse(intent, view)?;
                }
                continue;
            }
            if kind == Some("PivotTo") {
                if intent["instance_id"].as_str()!=character.as_deref()
                    || intent["player_id"].as_str()!=Some(player_id)
                { self.rejected_intents+=1; continue; }
                let frame=&intent["cframe"]["$cframe"];
                let position=received_vector_ref(frame.get("position")).ok_or(LivePhysicsError::InvalidIntent)?;
                let rotation=frame["rotation"].as_array().filter(|v|v.len()==9).ok_or(LivePhysicsError::InvalidIntent)?;
                let mut matrix=[0.;9];
                for (to,from) in matrix.iter_mut().zip(rotation) { *to=from.as_f64().ok_or(LivePhysicsError::InvalidIntent)?; }
                if !crate::physics_sender::validate_rotation(matrix) || position.iter().any(|v|v.abs()>=1e9) {
                    return Err(LivePhysicsError::InvalidIntent);
                }
                let root=intent["root_id"].as_str().ok_or(LivePhysicsError::InvalidIntent)?.to_owned();
                pending_pivot=Some((root,position,matrix,sequence));
                continue;
            }
            if kind == Some("AssemblyLinearVelocity") {
                let valid = intent["player_id"].as_str()==Some(player_id)
                    && intent["character_id"].as_str()==character.as_deref()
                    && intent["instance_id"]==intent["root_id"];
                if !valid { self.rejected_intents+=1; continue; }
                let velocity=received_vector_ref(intent.get("vector")).ok_or(LivePhysicsError::InvalidIntent)?;
                if velocity.iter().any(|v|v.abs()>1e6) { return Err(LivePhysicsError::InvalidIntent); }
                controls.push(intent);
                continue;
            }
            if kind == Some("BodyMoverVelocity") {
                let valid = intent["player_id"].as_str() == Some(player_id)
                    && intent["character_id"].as_str() == character.as_deref()
                    && intent["root_id"].as_str().is_some_and(|id| !id.is_empty());
                if !valid {
                    self.rejected_intents += 1;
                    continue;
                }
                let raw = intent
                    .get("velocity")
                    .or_else(|| intent.get("vector"))
                    .ok_or(LivePhysicsError::InvalidIntent)?;
                if !raw.is_null() {
                    let v = received_vector_ref(Some(raw)).ok_or(LivePhysicsError::InvalidIntent)?;
                    if v.iter().any(|c| c.abs() > 1e6) {
                        return Err(LivePhysicsError::InvalidIntent);
                    }
                }
                controls.push(intent);
                continue;
            }
            if kind == Some("WalkSpeed") {
                let valid = intent["instance_id"].as_str() == Some(humanoid.as_str())
                    && intent["player_id"].as_str() == Some(player_id)
                    && intent["character_id"].as_str() == character.as_deref();
                if !valid { self.rejected_intents += 1; continue; }
                intent["value"].as_f64().filter(|v| v.is_finite() && (0.0..=MAX_WALK_SPEED).contains(v))
                    .ok_or(LivePhysicsError::InvalidIntent)?;
                intent["received_sequence"].as_u64().ok_or(LivePhysicsError::InvalidIntent)?;
                controls.push(intent);
                continue;
            }
            if kind != Some("Move") && kind != Some("Jump") && kind != Some("MoveTo")
                && kind != Some("ChangeState") && kind != Some("SetStateEnabled") {
                continue;
            }
            let receiver = intent
                .get("instance_id")
                .and_then(serde_json::Value::as_str)
                .ok_or(LivePhysicsError::InvalidIntent)?;
            if receiver != humanoid && receiver != player_id {
                self.rejected_intents = self.rejected_intents.saturating_add(1);
                continue;
            }
            if matches!(kind,Some("Jump" | "ChangeState" | "SetStateEnabled")) {
                if receiver != humanoid { self.rejected_intents+=1; continue; }
                controls.push(intent);
                continue;
            }
            if kind == Some("MoveTo") {
                let part = match intent.get("part_id") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(value) => Some(value.as_str().filter(|id| !id.is_empty() && id.len() <= 1024)
                        .ok_or(LivePhysicsError::InvalidIntent)?.to_owned()),
                };
                self.move_to = Some(MoveToState {
                    target: received_vector_ref(intent.get("vector"))
                        .ok_or(LivePhysicsError::InvalidIntent)?,
                    part,
                    local: None,
                    started_at: now_monotonic,
                    sequence,
                });
                self.intent = MovementIntent {
                    direction: [0.0; 3],
                };
                continue;
            }
            self.move_to = None;
            let relative_to_camera = intent
                .get("relative_to_camera")
                .and_then(serde_json::Value::as_bool)
                .ok_or(LivePhysicsError::InvalidIntent)?;
            let direction = received_vector_ref(intent.get("vector"))
                .ok_or(LivePhysicsError::InvalidIntent)?;
            let direction = if relative_to_camera {
                camera_relative_direction(direction, intent.get("camera"))
                    .ok_or(LivePhysicsError::InvalidIntent)?
            } else {
                direction
            };
            self.camera_relative_intents = self
                .camera_relative_intents
                .saturating_add(u64::from(relative_to_camera));
            self.intent = MovementIntent { direction };
        }
        let char_children = character
            .as_deref()
            .and_then(|id| self.character_children.get(view, id));
        let cached_ready = self
            .cached_world
            .as_ref()
            .is_some_and(|cached| cached.snapshot_computed);
        let resolved = if cached_ready {
            self.cached_world
                .as_ref()
                .and_then(|cached| cached.snapshot.clone())
        } else {
            let cached_colliders = &mut self.cached_colliders;
            let collider_builds = &mut self.collider_builds;
            let computed = resolve_snapshot_parts(
                view,
                class_parents,
                player_id,
                user_id,
                client_scope,
                streaming_region_confirmed,
                Some(&humanoid),
                char_children,
                |char_str, root_str| {
                    let char_key = received_instance_key(char_str).unwrap_or(u64::MAX);
                    let root_key = received_instance_key(root_str).unwrap_or(u64::MAX);
                    if let Some(shared) = player_shared_id.as_ref() {
                        if let Some(entry) = cached_colliders.as_ref().filter(|entry| {
                            entry.world_generation == client_scope
                                && entry.world_sequence == view.sequence()
                                && entry.world_node_count == world_node_count
                                && entry.class_parents_hash == parents_hash
                                && entry.character_id == char_key
                                && entry.root_part_id == root_key
                                && Arc::ptr_eq(&entry.player_shared_id, shared)
                        }) {
                            return (Arc::clone(&entry.surfaces), entry.server_owner_id);
                        }
                    }
                    let (vec_surfaces, server_owner_id) = received_surfaces_excluding_and_terrain(
                        view,
                        class_parents,
                        Some(char_str),
                        Some(root_str),
                    );
                    *collider_builds = collider_builds.saturating_add(1);
                    let surfaces: Arc<[Aabb]> = vec_surfaces.into();
                    if let Some(shared) = player_shared_id.clone() {
                        *cached_colliders = Some(CachedColliderSet {
                            world_generation: client_scope,
                            world_sequence: view.sequence(),
                            world_node_count,
                            class_parents_hash: parents_hash,
                            character_id: char_key,
                            root_part_id: root_key,
                            player_shared_id: shared,
                            surfaces: Arc::clone(&surfaces),
                            server_owner_id,
                        });
                    } else {
                        *cached_colliders = None;
                    }
                    (surfaces, server_owner_id)
                },
            );
            if let Some(cached) = self.cached_world.as_mut() {
                cached.snapshot_computed = true;
                cached.snapshot = computed.clone();
            }
            computed
        };
        let Some(mut snapshot) = resolved else {
            self.simulator = None;
            self.frame = None;
            self.last_received_pose = None;
            self.intent = MovementIntent { direction: [0.; 3] };
            self.move_to = None;
            self.received_state_dirty = true;
            self.last_reason = "waiting_for_received_physics_properties";
            self.accept_gravity_without_body(view, intents, client_scope)?;
            return Ok(None);
        };
        snapshot.evidence.streaming_region_confirmed = streaming_region_confirmed;
        if !Arc::ptr_eq(&self.geometry, &snapshot.surfaces) {
            self.geometry = Arc::clone(&snapshot.surfaces);
        }
        if !snapshot.evidence.eligible() {
            self.simulator = None;
            self.frame = None;
            self.last_received_pose = None;
            self.intent = MovementIntent { direction: [0.; 3] };
            self.move_to = None;
            self.received_state_dirty = true;
            self.last_reason = if snapshot.evidence.anchored.is_none() {
                "anchored_unknown"
            } else if snapshot.evidence.anchored.is_some_and(|v| v.value) {
                "anchored"
            } else if !snapshot
                .evidence
                .ownership_granted
                .is_some_and(|flag| flag.value)
            {
                "not_owned_by_this_session"
            } else if !snapshot.evidence.assembly_root_confirmed {
                "assembly_root_unknown"
            } else if !streaming_region_confirmed {
                "waiting_for_streaming_region"
            } else {
                "received_authority_incomplete"
            };
            self.accept_gravity_without_body(view, intents, client_scope)?;
            return Ok(None);
        }
        let root_key = snapshot.root_id.as_str();
        let workspace = snapshot.workspace_id.as_str();
        let local_gravity = self.gravity_setting.effective(view, workspace, client_scope);
        let received_rotation = snapshot.received_rotation;
        let received_pose = (snapshot.body.center, received_rotation, self.received_pose_revision);
        let received_velocity = (snapshot.body.velocity, self.received_velocity_revision);
        let walk_speed_revision = snapshot.walk_speed_revision;
        let received_walk_speed = (snapshot.walk_speed, walk_speed_revision);
        if self.last_received_walk_speed != Some(received_walk_speed)
            || self.simulator.as_ref().is_none_or(|s| s.binding() != snapshot.evidence.binding)
        {
            self.walk_speed_override = None;
        }
        self.last_received_walk_speed = Some(received_walk_speed);
        let reset_rotation = self.last_received_pose != Some(received_pose)
            || self.simulator.as_ref().is_none_or(|s| s.binding() != snapshot.evidence.binding);
        match self.simulator.as_mut() {
            Some(simulator) if simulator.binding() == snapshot.evidence.binding => {
                if self.last_received_pose != Some(received_pose)
                    && snapshot.revision > simulator.received_revision()
                {
                    simulator.reconcile_received_arc(
                        snapshot.evidence,
                        snapshot.revision,
                        now_monotonic,
                        snapshot.body,
                        snapshot.gravity,
                        snapshot.walk_speed,
                        Arc::clone(&snapshot.surfaces),
                    )?;
                } else {
                    // An unrelated world update is not a correction to this root.
                    simulator.gravity = snapshot.gravity;
                    simulator.stepper.gravity = snapshot.gravity;
                    simulator.walk_speed = snapshot.walk_speed;
                    simulator.set_surfaces(Arc::clone(&snapshot.surfaces));
                    simulator.state.half_size = snapshot.body.half_size;
                    if self.last_received_velocity != Some(received_velocity) {
                        // A velocity-only receipt must not teleport the body to
                        // the last separately received position.
                        simulator.state.velocity = snapshot.body.velocity;
                        simulator.velocity_pending = true;
                        if simulator.state.velocity[1] > 0. {
                            simulator.state.grounded = false;
                        }
                    }
                }
            }
            _ => {
                self.simulator = Some(LivePhysicsSimulator::from_received_arc(
                    snapshot.evidence,
                    snapshot.revision,
                    now_monotonic,
                    snapshot.body,
                    snapshot.gravity,
                    snapshot.walk_speed,
                    Arc::clone(&snapshot.surfaces),
                )?);
                self.received_state_dirty = true;
            }
        }
        self.last_received_pose = Some(received_pose);
        self.last_received_velocity = Some(received_velocity);
        let simulator = self.simulator.as_mut().unwrap();
        if let Some(speed) = self.walk_speed_override { simulator.walk_speed = speed; }
        if let Some(gravity) = local_gravity {
            simulator.gravity = gravity;
            simulator.stepper.gravity = gravity;
        }
        if reset_rotation { if let Some(rotation)=received_rotation { simulator.rotation=rotation; } }
        if let Some((root,position,rotation,sequence))=pending_pivot {
            if root==root_key {
                simulator.apply_pivot(position,rotation,now_monotonic)?;
                self.accepted_pivots+=1;
                // A later MoveTo in the same batch belongs to the new pose.
                if self.move_to.as_ref().is_some_and(|target| target.sequence < sequence) {
                    self.move_to = None;
                    self.intent = MovementIntent { direction: [0.; 3] };
                }
            } else { self.rejected_intents+=1; }
        }
        if self.received_state_dirty {
            let value = view.get_property(&humanoid, "HumanoidStateType");
            let state = value
                .as_ref()
                .and_then(|v| v.as_i64().or_else(|| v["$enum"]["value"].as_i64()));
            if let Some(code) = state.and_then(|s| u64::try_from(s).ok()) {
                simulator.apply_humanoid_state(code);
            } else {
                simulator.free_motion = false;
                simulator.flying = false;
                simulator.active_state = None;
            }
            self.received_state_dirty = false;
        }
        for control in controls {
            match control["kind"].as_str() {
                Some("Gravity") => {
                    match self.gravity_setting.apply(view, control, client_scope, Some(workspace))? {
                        Some(gravity) => {
                            simulator.gravity = gravity;
                            simulator.stepper.gravity = gravity;
                        }
                        None => self.rejected_intents += 1,
                    }
                }
                Some("WalkSpeed") => {
                    let observed = control["received_sequence"].as_u64().unwrap();
                    if observed < walk_speed_revision || observed > view.sequence() {
                        self.rejected_intents += 1;
                        continue;
                    }
                    let speed = control["value"].as_f64().unwrap();
                    simulator.walk_speed = speed;
                    self.walk_speed_override = Some(speed);
                    self.accepted_walk_speed_writes += 1;
                }
                Some("AssemblyLinearVelocity") => {
                    if control["root_id"].as_str()!=Some(root_key) { self.rejected_intents+=1;continue; }
                    simulator.state.velocity=received_vector_ref(control.get("vector")).ok_or(LivePhysicsError::InvalidIntent)?;
                    simulator.velocity_pending=true;
                    if simulator.state.velocity[1]>0. {simulator.state.grounded=false;}
                    self.accepted_velocities+=1;
                }
                Some("BodyMoverVelocity") => {
                    if control["root_id"].as_str() != Some(root_key) {
                        self.rejected_intents += 1;
                        continue;
                    }
                    let raw = control
                        .get("velocity")
                        .or_else(|| control.get("vector"))
                        .ok_or(LivePhysicsError::InvalidIntent)?;
                    if raw.is_null() {
                        let had_mover = simulator.mover_velocity.is_some();
                        simulator.set_mover_velocity(None)?;
                        if had_mover && !simulator.free_motion && !simulator.velocity_pending {
                            let h = crate::movement_math::horizontal_input(self.intent.direction);
                            simulator.state.velocity[0] = h[0] * simulator.walk_speed;
                            simulator.state.velocity[2] = h[2] * simulator.walk_speed;
                            if simulator.state.velocity[1] > 0.0 {
                                simulator.state.velocity[1] = 0.0;
                            }
                        }
                    } else {
                        let v =
                            received_vector_ref(Some(raw)).ok_or(LivePhysicsError::InvalidIntent)?;
                        simulator.set_mover_velocity(Some(v))?;
                    }
                    self.accepted_velocities += 1;
                }
                Some("ChangeState" | "SetStateEnabled") => {
                    let state = control["state_value"]
                        .as_u64()
                        .filter(|v| *v <= 18)
                        .ok_or(LivePhysicsError::InvalidIntent)?;
                    let name = humanoid_state_name(state).ok_or(LivePhysicsError::InvalidIntent)?;
                    if control["state"].as_str() != Some(name) {
                        return Err(LivePhysicsError::InvalidIntent);
                    }
                    let mask = 1u32 << state;
                    if control["kind"] == "SetStateEnabled" {
                        let enabled = control["enabled"]
                            .as_bool()
                            .ok_or(LivePhysicsError::InvalidIntent)?;
                        if enabled {
                            simulator.state_enabled |= mask;
                        } else {
                            simulator.state_enabled &= !mask;
                        }
                    } else if simulator.state_enabled & mask != 0 {
                        simulator.apply_humanoid_state(state);
                        if state == 3
                            && simulator.mover_velocity.is_none()
                            && simulator.state.velocity[1] <= 0.0
                        {
                            let _ = simulator.apply_jump(50.0);
                        }
                        self.accepted_state_changes += 1;
                    } else {
                        self.rejected_intents += 1;
                    }
                }
                Some("Jump") => {
                    let empty=serde_json::json!({});
                    let settings=control.get("jump_settings").unwrap_or(&empty);
                    let accepted=match jump_speed(settings,simulator.gravity) {
                        Some(speed) if speed>0. && !simulator.free_motion => simulator.apply_jump(speed)?,
                        _=>false,
                    };
                    if accepted {self.accepted_jumps+=1;} else {
                        self.rejected_jumps+=1;
                    }
                }
                _=>unreachable!(),
            }
        }
        if let Some(target) = self.move_to.as_ref() {
            let sequence = target.sequence;
            if now_monotonic - target.started_at >= 8.0 {
                self.move_to = None;
                self.intent = MovementIntent {
                    direction: [0.0; 3],
                };
                self.expired_move_to = self.expired_move_to.saturating_add(1);
                self.move_to_result = Some((sequence, false));
            } else if let Some(goal) = target.resolve(view, class_parents, workspace) {
                let position = simulator.position();
                let direction = [
                    goal[0] - position[0],
                    0.0,
                    goal[2] - position[2],
                ];
                if direction[0].hypot(direction[2]) <= 1.0 {
                    self.move_to = None;
                    self.intent = MovementIntent {
                        direction: [0.0; 3],
                    };
                    self.completed_move_to = self.completed_move_to.saturating_add(1);
                    self.move_to_result = Some((sequence, true));
                } else {
                    self.intent = MovementIntent { direction };
                }
            } else {
                // A streamed-out target has no observed goal. Stop steering until
                // its pose returns or the original MoveTo deadline expires.
                self.intent = MovementIntent { direction: [0.; 3] };
            }
        }
        let frame = simulator.advance_with_policy(now_monotonic, self.intent, true)?;
        self.fixed_steps = self.fixed_steps.saturating_add(frame.fixed_steps as u64);
        self.simulated_seconds += frame.simulated_seconds;
        self.dropped_seconds += frame.dropped_seconds;
        self.ground_contacts = self
            .ground_contacts
            .saturating_add(frame.ground_contacts as u64);
        self.last_reason = "active";
        self.frame = Some(frame);
        Ok(self.frame)
    }

    fn accept_gravity_without_body(&mut self, view: &WorldView,
        intents: &[serde_json::Value], scope: u64) -> Result<(), LivePhysicsError> {
        for intent in intents.iter().filter(|intent| intent["kind"] == "Gravity") {
            if self.gravity_setting.apply(view, intent, scope, None)?.is_none() {
                self.rejected_intents += 1;
            }
        }
        Ok(())
    }

    pub fn feedback(&self) -> Option<serde_json::Value> {
        let frame = self.frame?;
        let humanoid = self.humanoid.as_ref()?;
        let root = format!(
            "{}:{}",
            frame.binding.root_part_id >> 32,
            frame.binding.root_part_id as u32
        );
        let (state_name, state_val) = match self.simulator.as_ref().and_then(|s| s.active_state) {
            Some(code) => (
                humanoid_state_name(u64::from(code)).unwrap_or("Running"),
                i32::from(code),
            ),
            None if frame.grounded => ("Running", 8),
            None => ("Freefall", 5),
        };
        let mut feedback = serde_json::json!({
            "humanoid_id":humanoid,
            "state":{"name":state_name,"value":state_val},
            "running_speed":frame.velocity[0].hypot(frame.velocity[2]),
            "move_input":crate::movement_math::horizontal_input(self.intent.direction),
            "move_sequence":self.cursor,
            "motion":{"root_id":root,"linear_velocity":frame.velocity},
            "engine_poses":{
                "character_id":format!("{}:{}",frame.binding.character_id >> 32,frame.binding.character_id as u32),
                "root_id":root,"frames":[{"id":root,"cframe":{"$cframe":{
                    "position":frame.position,"rotation":frame.rotation}}}]
            }
        });
        if let Some((sequence, reached)) = self.move_to_result {
            feedback["move_to_result"] = serde_json::json!({"sequence":sequence,"reached":reached});
        }
        Some(feedback)
    }

    pub fn report(&self) -> serde_json::Value {
        serde_json::json!({
            "active":self.simulator.is_some(),
            "status":self.last_reason,
            "fixed_steps":self.fixed_steps,
            "simulated_seconds":self.simulated_seconds,
            "dropped_seconds":self.dropped_seconds,
            "ground_contacts":self.ground_contacts,
            "ground_collider_count":self.geometry.len(),
            "character_header_scans":self.character_children.scans(),
            "collision_model":"static_axis_aligned_basepart_bounds",
            "server_acceptance_confirmed":false,
            "movement_cursor":self.cursor,
            "rejected_intents":self.rejected_intents,
            "accepted_pivots":self.accepted_pivots,
            "accepted_velocity_writes":self.accepted_velocities,
            "accepted_state_changes":self.accepted_state_changes,
            "accepted_walk_speed_writes":self.accepted_walk_speed_writes,
            "accepted_gravity_writes":self.gravity_setting.accepted,
            "gravity":self.simulator.as_ref().map(|s|s.gravity),
            "walk_speed":self.simulator.as_ref().map(|s|s.walk_speed),
            "physics_state":self.simulator.as_ref().is_some_and(|s|s.free_motion),
            "flying_state":self.simulator.as_ref().is_some_and(|s|s.flying),
            "mover_velocity":self.simulator.as_ref().and_then(|s|s.mover_velocity),
            "camera_relative_intents":self.camera_relative_intents,
            "accepted_jumps":self.accepted_jumps,
            "rejected_jumps":self.rejected_jumps,
            "completed_move_to":self.completed_move_to,
            "expired_move_to":self.expired_move_to,
            "move_to":self.move_to.as_ref().map(|target| serde_json::json!({
                "target":target.target,"part_id":target.part,"sequence":target.sequence,"started_at":target.started_at
            })),
            "frame":self.frame.map(|frame| serde_json::json!({
                "position":frame.position,"rotation":frame.rotation,"velocity":frame.velocity,"grounded":frame.grounded,
                "based_on_received_revision":frame.based_on_received_revision,
                "server_acceptance_confirmed":frame.server_acceptance_confirmed
            }))
        })
    }
}

fn validate_snapshot_parts(
    body: &BodyState,
    received_at_monotonic: f64,
    gravity: f64,
    walk_speed: f64,
    surfaces_len: usize,
) -> Result<(), LivePhysicsError> {
    body.validate().map_err(map_physics_error)?;
    if !received_at_monotonic.is_finite()
        || received_at_monotonic < 0.0
        || !gravity.is_finite()
        || gravity < 0.0
        || !walk_speed.is_finite()
        || !(0.0..=MAX_WALK_SPEED).contains(&walk_speed)
        || surfaces_len > 65_536
    {
        return Err(
            if !walk_speed.is_finite() || !(0.0..=MAX_WALK_SPEED).contains(&walk_speed) {
                LivePhysicsError::InvalidWalkSpeed
            } else {
                LivePhysicsError::InvalidSnapshot
            },
        );
    }
    Ok(())
}

fn map_physics_error(_: PhysicsError) -> LivePhysicsError {
    LivePhysicsError::InvalidPhysics
}

#[cfg(test)]
mod tests {
    use super::*;

    fn received_world(owner: f64) -> rove_client_core::world::WorldStore {
        rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({
            "version":1,"sequence":10,"nodes":[
                {"id":"1:1","class_name":"Players","parent":null,"properties":{}},
                {"id":"1:2","class_name":"Player","parent":"1:1","properties":{
                    "UserId":42,"Character":{"$ref":"1:3"}}},
                {"id":"1:3","class_name":"Model","parent":"1:4","properties":{}},
                {"id":"1:4","class_name":"Workspace","parent":null,"properties":{"Gravity":196.2}},
                {"id":"1:5","class_name":"Humanoid","parent":"1:3","properties":{"WalkSpeed":16.0}},
                {"id":"1:6","class_name":"Part","name":"HumanoidRootPart","parent":"1:3","properties":{
                    "CFrame":{"$cframe":{"position":[0,2,0]}},"Size":{"$vector3":[2,4,2]},
                    "Anchored":false,"NetworkOwnerV3":owner,"AssemblyRootPart":{"$ref":"1:6"}}},
                {"id":"1:7","class_name":"SpawnLocation","parent":"1:4","properties":{
                    "Anchored":true,"CanCollide":true,"Size":{"$vector3":[20,1,20]},
                    "CFrame":{"position":[0,-0.5,0],"rotation_id":2}}}
            ]
        }))
        .unwrap()
    }

    fn test_parents() -> HashMap<String, String> {
        HashMap::from([
            ("Part".into(), "BasePart".into()),
            ("SpawnLocation".into(), "Part".into()),
        ])
    }

    #[test]
    fn relative_move_to_requires_a_valid_received_part_pose_in_the_same_workspace() {
        let mut world = received_world(7.);
        let mut target = MoveToState { target: [2., 3., 4.], part: Some("1:7".into()), local: None, started_at: 1., sequence: 1 };
        assert_eq!(target.resolve(&world.view(), &test_parents(), "1:4"), Some([2., 2.5, 4.]));
        assert_eq!(target.resolve(&world.view(), &test_parents(), "other"), None);
        target.part = Some("1:3".into());
        assert_eq!(target.resolve(&world.view(), &test_parents(), "1:4"), None);
        target.part = Some("1:7".into());
        world.apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":11,"actions":[
            {"kind":"set","sequence":11,"id":"1:7","fields":{"CFrame":{"position":[0,0,0],"rotation":[0,0,0,0,0,0,0,0,0]}}}
        ]})).unwrap();
        assert_eq!(target.resolve(&world.view(), &test_parents(), "1:4"), None);
        world.apply_delta(&serde_json::json!({"version":1,"delta":true,"sequence":12,"actions":[
            {"kind":"remove","sequence":12,"id":"1:7"}
        ]})).unwrap();
        assert_eq!(target.resolve(&world.view(), &test_parents(), "1:4"), None);
    }

    #[test]
    fn unrelated_world_updates_do_not_reset_local_motion() {
        let world = received_world(7.0);
        let mut prediction = LocalPrediction::default();
        let intent = serde_json::json!({"sequence":1,"kind":"Move","instance_id":"1:5",
            "vector":[1,0,0],"relative_to_camera":false});
        prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[intent],
                1.0,
            )
            .unwrap();
        let mut source = world.to_snapshot();
        source["sequence"] = serde_json::json!(11);
        let updated = rove_client_core::world::WorldStore::from_snapshot(&source).unwrap();
        let first = prediction
            .advance(
                &updated.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[],
                1.05,
            )
            .unwrap()
            .unwrap();
        assert!(first.position[0] > 0.6);
        source["sequence"] = serde_json::json!(12);
        let updated = rove_client_core::world::WorldStore::from_snapshot(&source).unwrap();
        let second = prediction
            .advance(
                &updated.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[],
                1.10,
            )
            .unwrap()
            .unwrap();
        assert!(second.position[0] > first.position[0] + 0.6);
        assert!(prediction.report()["fixed_steps"].as_u64().unwrap() > 0);
        // Losing ownership must immediately stop producing frames.
        assert!(prediction
            .advance(
                &received_world(8.).view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[],
                1.12
            )
            .unwrap()
            .is_none());
    }

    #[test]
    fn streamed_raw_properties_use_verified_defaults_without_modifying_the_world() {
        let mut source = received_world(7.).to_snapshot();
        for node in source["nodes"].as_array_mut().unwrap() {
            match node["id"].as_str().unwrap() {
                "1:3" => node["properties"]["PrimaryPart"] = serde_json::json!({"$ref":"1:6"}),
                "1:4" => {
                    node["top_container_flags"] = serde_json::json!([true, false]);
                }
                "1:5" => {
                    node["received_creation_complete"] = serde_json::json!(true);
                }
                "1:6" => {
                    node["received_creation_complete"] = serde_json::json!(true);
                    node.as_object_mut().unwrap().remove("name");
                    node["properties"]["Name"] =
                        serde_json::json!({"$bytes_hex":"48756d616e6f6964526f6f7450617274"});
                    let properties = node["properties"].as_object_mut().unwrap();
                    properties.remove("Anchored");
                    properties.remove("AssemblyRootPart");
                    let size = properties.remove("Size").unwrap();
                    properties.insert("size".into(), size);
                    properties.remove("CFrame");
                    properties.insert(
                        "ReplicationPV".into(),
                        serde_json::json!({"position":[0,5,0],"rotation":1}),
                    );
                }
                _ => {}
            }
        }
        let world = rove_client_core::world::WorldStore::from_snapshot(&source).unwrap();
        let before = world.to_snapshot();
        let snapshot =
            received_snapshot(&world.view(), &test_parents(), "1:2", 42, 7, true, 1.).unwrap();
        assert!(snapshot.evidence.eligible());
        assert_eq!(
            snapshot.evidence.anchored.unwrap().source,
            EvidenceSource::VerifiedConstructorDefault
        );
        assert_eq!(snapshot.body.center, [0., 5., 0.]);
        assert!(snapshot.gravity > 190.);
        assert_eq!(world.to_snapshot(), before);
        // Workspace resolves its pinned default Gravity (196.2) even without
        // explicit Gravity or top_container_flags.
        let mut default_ws = source.clone();
        for node in default_ws["nodes"].as_array_mut().unwrap() {
            if node["id"] == "1:4" {
                node.as_object_mut().unwrap().remove("top_container_flags");
                node["properties"]
                    .as_object_mut()
                    .unwrap()
                    .remove("Gravity");
            }
        }
        let default_ws = rove_client_core::world::WorldStore::from_snapshot(&default_ws).unwrap();
        let ws_snapshot =
            received_snapshot(&default_ws.view(), &test_parents(), "1:2", 42, 7, true, 1.)
                .unwrap();
        assert!((ws_snapshot.gravity - 196.2).abs() < 1e-9);

        // Incomplete creation on non-Workspace instances still withholds defaults.
        let mut unknown = source.clone();
        for node in unknown["nodes"].as_array_mut().unwrap() {
            if node["id"] == "1:5" {
                node.as_object_mut()
                    .unwrap()
                    .remove("received_creation_complete");
                node["properties"]
                    .as_object_mut()
                    .unwrap()
                    .remove("WalkSpeed");
            }
        }
        let unknown = rove_client_core::world::WorldStore::from_snapshot(&unknown).unwrap();
        assert!(
            received_snapshot(&unknown.view(), &test_parents(), "1:2", 42, 7, true, 1.).is_none()
        );
    }

    #[test]
    fn live_hitch_caps_simulation_and_counts_dropped_time() {
        let world = received_world(7.);
        let mut prediction = LocalPrediction::default();
        prediction
            .advance(&world.view(), &test_parents(), "1:2", 42, 7, true, &[], 1.)
            .unwrap();
        let frame = prediction
            .advance(&world.view(), &test_parents(), "1:2", 42, 7, true, &[], 3.)
            .unwrap()
            .unwrap();
        assert!(frame.simulated_seconds <= 0.25 + 1e-9);
        assert!(frame.dropped_seconds >= 1.75);
    }

    #[test]
    fn received_character_snapshot_drives_detached_prediction() {
        let world = received_world(7.0);
        let snapshot =
            received_snapshot(&world.view(), &test_parents(), "1:2", 42, 7, true, 1.0).unwrap();
        assert!(snapshot.evidence.assembly_root_confirmed);
        assert!(snapshot.body.grounded);
        assert_eq!(snapshot.body.half_size, [1.0, 2.0, 1.0]);
        assert_eq!(
            snapshot.surfaces,
            vec![Aabb::new([-10.0, -1.0, -10.0], [10.0, 0.0, 10.0]).unwrap()]
        );
        let mut simulator = LivePhysicsSimulator::from_received(snapshot).unwrap();
        simulator
            .advance(
                1.0,
                MovementIntent {
                    direction: [0.0; 3],
                },
            )
            .unwrap();
        let frame = simulator
            .advance(
                1.02,
                MovementIntent {
                    direction: [3.0, 0.0, 0.0],
                },
            )
            .unwrap();
        assert!(frame.position[0] > 0.0);
        assert!(!frame.server_acceptance_confirmed);

        let wrong_owner = received_world(8.0);
        let snapshot = received_snapshot(
            &wrong_owner.view(),
            &test_parents(),
            "1:2",
            42,
            7,
            true,
            1.0,
        )
        .unwrap();
        assert_eq!(
            LivePhysicsSimulator::from_received(snapshot).unwrap_err(),
            LivePhysicsError::MissingOrUntrustedAuthorityEvidence
        );
    }

    #[test]
    fn ordered_move_records_drive_only_the_received_humanoid() {
        let world = received_world(7.0);
        let mut prediction = LocalPrediction::default();
        let intents = [serde_json::json!({"sequence":1,"kind":"Move",
            "instance_id":"1:5","vector":[3,0,0],"relative_to_camera":false})];
        prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &intents,
                1.0,
            )
            .unwrap();
        let frame = prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[],
                1.02,
            )
            .unwrap()
            .unwrap();
        assert!(frame.position[0] > 0.0);
        assert_eq!(prediction.report()["movement_cursor"], 1);

        let player_move = [serde_json::json!({"sequence":2,"kind":"Move",
            "instance_id":"1:2","vector":[0,0,-1],"relative_to_camera":false})];
        prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &player_move,
                1.04,
            )
            .unwrap();
        assert_eq!(prediction.report()["movement_cursor"], 2);
        assert_eq!(prediction.report()["rejected_intents"], 0);

        let rejected = [serde_json::json!({"sequence":3,"kind":"Move",
            "instance_id":"other","vector":[3,0,0],"relative_to_camera":false})];
        prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &rejected,
                1.06,
            )
            .unwrap();
        assert_eq!(prediction.report()["rejected_intents"], 1);
        assert!(prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &rejected,
                1.08
            )
            .is_err());
    }

    #[test]
    fn camera_pitch_and_vertical_fallback_preserve_partial_input_strength() {
        let half = 0.5_f64;
        let vertical = (3.0_f64).sqrt() / 2.0;
        for rotation in [
            [0., vertical, half, 0., half, -vertical, -1., 0., 0.],
            [0., 1., 0., 0., 0., -1., -1., 0., 0.],
        ] {
            let camera = serde_json::json!({"rotation":rotation});
            let output = camera_relative_direction([0., 500., -0.25], Some(&camera)).unwrap();
            assert!((output[0] + 0.25).abs() < 1e-12);
            assert_eq!(output[1], 0.);
            assert!(output[2].abs() < 1e-12);
            let diagonal = camera_relative_direction([3., 0., -4.], Some(&camera)).unwrap();
            assert!((diagonal[0].hypot(diagonal[2]) - 1.).abs() < 1e-12);
        }
    }

    #[test]
    fn camera_relative_move_uses_captured_horizontal_orientation() {
        let world = received_world(7.0);
        let mut prediction = LocalPrediction::default();
        let intent = serde_json::json!({"sequence":1,"kind":"Move","instance_id":"1:5",
            "vector":[1,0,-1],"relative_to_camera":true,"camera":{
                "rotation":[1,0,0,0,1,0,0,0,1]}});
        prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[intent],
                1.0,
            )
            .unwrap();
        let frame = prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[],
                1.02,
            )
            .unwrap()
            .unwrap();
        assert!(frame.position[0] > 0.0 && frame.position[2] < 0.0);
        assert_eq!(prediction.report()["camera_relative_intents"], 1);

        let mut rotated = LocalPrediction::default();
        let intent = serde_json::json!({"sequence":1,"kind":"Move","instance_id":"1:5",
            "vector":[0,0,-1],"relative_to_camera":true,"camera":{
                "rotation":[0,0,1,0,1,0,-1,0,0]}});
        rotated
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[intent],
                1.0,
            )
            .unwrap();
        let frame = rotated
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[],
                1.02,
            )
            .unwrap()
            .unwrap();
        assert!(frame.position[0] < 0.0 && frame.position[2].abs() < 1e-9);

        let invalid = serde_json::json!({"sequence":1,"kind":"Move","instance_id":"1:5",
            "vector":[1,0,0],"relative_to_camera":true,"camera":{"rotation":vec![0;9]}});
        assert_eq!(
            LocalPrediction::default()
                .advance(
                    &world.view(),
                    &test_parents(),
                    "1:2",
                    42,
                    7,
                    true,
                    &[invalid],
                    1.0
                )
                .unwrap_err(),
            LivePhysicsError::InvalidIntent
        );
    }

    #[test]
    fn jumps_require_ground_and_use_native_strength_modes() {
        let mut snapshot = snapshot();
        snapshot.body.grounded = true;
        let mut simulator = LivePhysicsSimulator::from_received(snapshot).unwrap();
        assert_eq!(simulator.apply_jump(50.0), Ok(true));
        simulator.advance(1.0, idle()).unwrap();
        let frame = simulator.advance(1.02, idle()).unwrap();
        assert!(frame.position[1] > 1.0 && frame.velocity[1] > 0.0);
        assert_eq!(simulator.apply_jump(50.0), Ok(false));

        let height = serde_json::json!({"UseJumpPower":false,"JumpHeight":2.0});
        assert!((jump_speed(&height, 10.0).unwrap() - 40.0f64.sqrt()).abs() < 1e-12);
        assert!(jump_speed(&serde_json::json!({"Health":0}), 10.0).is_none());
        assert!(jump_speed(&serde_json::json!({"JumpPower":1001}), 10.0).is_none());

        let world = received_world(7.0);
        let jump = [
            serde_json::json!({"sequence":1,"kind":"Jump","instance_id":"1:5",
            "jump_settings":{"JumpPower":50}}),
        ];
        let mut prediction = LocalPrediction::default();
        prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &jump,
                1.0,
            )
            .unwrap();
        assert_eq!(prediction.report()["accepted_jumps"], 1);
        assert_eq!(prediction.report()["rejected_jumps"], 0);
    }

    #[test]
    fn move_to_tracks_targets_arrival_and_move_cancellation() {
        let world = received_world(7.0);
        let target = [
            serde_json::json!({"sequence":1,"kind":"MoveTo","instance_id":"1:5",
            "vector":[2,0,0],"relative_to_camera":false}),
        ];
        let mut prediction = LocalPrediction::default();
        prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &target,
                1.0,
            )
            .unwrap();
        let frame = prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &[],
                1.02,
            )
            .unwrap()
            .unwrap();
        assert!(frame.position[0] > 0.0);
        assert_eq!(prediction.report()["move_to"]["sequence"], 1);

        let cancel = [
            serde_json::json!({"sequence":2,"kind":"Move","instance_id":"1:5",
            "vector":[0,0,0],"relative_to_camera":false}),
        ];
        let frame = prediction
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &cancel,
                1.04,
            )
            .unwrap()
            .unwrap();
        assert!(prediction.report()["move_to"].is_null());
        assert_eq!(frame.velocity[0], 0.0);

        let mut reached = LocalPrediction::default();
        let near = [
            serde_json::json!({"sequence":1,"kind":"MoveTo","instance_id":"1:5",
            "vector":[0.5,0,0],"relative_to_camera":false}),
        ];
        reached
            .advance(
                &world.view(),
                &test_parents(),
                "1:2",
                42,
                7,
                true,
                &near,
                1.0,
            )
            .unwrap();
        assert_eq!(reached.report()["completed_move_to"], 1);
        assert!(reached.report()["move_to"].is_null());
    }

    fn evidence() -> OwnCharacterEvidence {
        OwnCharacterEvidence {
            binding: OwnBinding {
                world_generation: 7,
                user_id: 42,
                character_id: 100,
                root_part_id: 101,
            },
            own_player_confirmed: true,
            character_model_confirmed: true,
            humanoid_confirmed: true,
            root_part_confirmed: true,
            root_in_workspace_confirmed: true,
            assembly_root_confirmed: true,
            streaming_region_confirmed: true,
            anchored: Some(ReceivedFlag {
                value: false,
                source: EvidenceSource::ServerReplication,
            }),
            network_owner_scope: Some(9),
            server_owner_id: Some(1),
            client_scope: Some(9),
            ownership_granted: Some(ReceivedFlag {
                value: true,
                source: EvidenceSource::ServerReplication,
            }),
            server_authority_mode: Some(ReceivedFlag {
                value: false,
                source: EvidenceSource::ServerReplication,
            }),
        }
    }

    fn snapshot() -> ReceivedPhysicsSnapshot {
        ReceivedPhysicsSnapshot {
            evidence: evidence(),
            revision: 10,
            received_at_monotonic: 1.0,
            body: BodyState {
                center: [0.0, 1.0, 0.0],
                velocity: [0.0; 3],
                half_size: [0.5; 3],
                grounded: false,
            },
            gravity: 196.2,
            walk_speed: 10.0,
            surfaces: vec![Aabb::new([-10.0, -1.0, -10.0], [10.0, 0.0, 10.0]).unwrap()],
        }
    }

    fn idle() -> MovementIntent {
        MovementIntent {
            direction: [0.0; 3],
        }
    }

    #[test]
    fn rejects_unconfirmed_or_non_server_ownership_and_readiness() {
        let mut no_owner = snapshot();
        no_owner.evidence.ownership_granted = None;
        assert_eq!(
            LivePhysicsSimulator::from_received(no_owner).unwrap_err(),
            LivePhysicsError::MissingOrUntrustedAuthorityEvidence
        );

        let mut guessed_owner = snapshot();
        guessed_owner.evidence.ownership_granted = Some(ReceivedFlag {
            value: true,
            source: EvidenceSource::LocalDefault,
        });
        assert_eq!(
            LivePhysicsSimulator::from_received(guessed_owner).unwrap_err(),
            LivePhysicsError::MissingOrUntrustedAuthorityEvidence
        );

        let mut unready = snapshot();
        unready.evidence.humanoid_confirmed = false;
        assert_eq!(
            LivePhysicsSimulator::from_received(unready).unwrap_err(),
            LivePhysicsError::MissingOrUntrustedAuthorityEvidence
        );

        let mut anchored = snapshot();
        anchored.evidence.anchored = Some(ReceivedFlag {
            value: true,
            source: EvidenceSource::ServerReplication,
        });
        assert_eq!(
            LivePhysicsSimulator::from_received(anchored).unwrap_err(),
            LivePhysicsError::MissingOrUntrustedAuthorityEvidence
        );
    }

    #[test]
    fn reconciles_newer_received_snapshot_for_same_character() {
        let mut simulator = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        let mut received = snapshot();
        received.revision = 11;
        received.received_at_monotonic = 1.1;
        received.body.center = [3.0, 2.0, 4.0];
        received.body.velocity = [1.0, 2.0, 3.0];
        simulator.reconcile_received(received).unwrap();
        assert_eq!(simulator.received_revision(), 11);
        let frame = simulator.advance(1.1, idle()).unwrap();
        assert_eq!(frame.position, [3.0, 2.0, 4.0]);
        assert_eq!(frame.velocity[1], 2.0);
        assert_eq!(frame.based_on_received_revision, 11);
        assert!(!frame.server_acceptance_confirmed);
    }

    #[test]
    fn gravity_falls_onto_received_floor() {
        let mut simulator = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        simulator.advance(1.0, idle()).unwrap();
        let frame = simulator.advance(1.1, idle()).unwrap();
        assert!(frame.fixed_steps > 0);
        assert!(frame.ground_contacts > 0);
        assert!(frame.grounded);
        assert!((frame.position[1] - 0.5).abs() < 1.0e-6);
        assert_eq!(frame.velocity[1], 0.0);
    }

    #[test]
    fn movement_intent_is_normalized_and_rejects_invalid_bounds() {
        let mut simulator = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        simulator.advance(1.0, idle()).unwrap();
        let frame = simulator
            .advance(
                1.1,
                MovementIntent {
                    direction: [3.0, 900.0, 4.0],
                },
            )
            .unwrap();
        assert!((frame.velocity[0] - 6.0).abs() < 1.0e-9);
        assert!((frame.velocity[2] - 8.0).abs() < 1.0e-9);
        assert_eq!(frame.velocity[1], 0.0);

        let mut simulator = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        simulator.advance(1.0, idle()).unwrap();
        assert_eq!(
            simulator.advance(
                1.1,
                MovementIntent {
                    direction: [f64::NAN, 0.0, 0.0],
                }
            ),
            Err(LivePhysicsError::InvalidIntent)
        );

        let mut simulator = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        simulator.advance(1.0, idle()).unwrap();
        assert_eq!(
            simulator.advance(1.3, idle()),
            Err(LivePhysicsError::InvalidTime)
        );
    }

    #[test]
    fn respawn_or_session_change_invalidates_old_prediction() {
        let changes: [fn(&mut OwnBinding); 3] = [
            |binding: &mut OwnBinding| binding.character_id += 1,
            |binding: &mut OwnBinding| binding.root_part_id += 1,
            |binding: &mut OwnBinding| binding.world_generation += 1,
        ];
        for change in changes {
            let mut simulator = LivePhysicsSimulator::from_received(snapshot()).unwrap();
            let mut received = snapshot();
            received.revision += 1;
            received.received_at_monotonic += 0.1;
            change(&mut received.evidence.binding);
            assert_eq!(
                simulator.reconcile_received(received),
                Err(LivePhysicsError::BindingChanged)
            );
            assert_eq!(
                simulator.advance(1.1, idle()),
                Err(LivePhysicsError::Invalidated)
            );
        }

        let mut simulator = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        let mut lost_ownership = snapshot();
        lost_ownership.revision += 1;
        lost_ownership.received_at_monotonic += 0.1;
        lost_ownership.evidence.ownership_granted = Some(ReceivedFlag {
            value: false,
            source: EvidenceSource::ServerReplication,
        });
        assert_eq!(
            simulator.reconcile_received(lost_ownership),
            Err(LivePhysicsError::MissingOrUntrustedAuthorityEvidence)
        );
        assert_eq!(
            simulator.advance(1.1, idle()),
            Err(LivePhysicsError::Invalidated)
        );
    }

    #[test]
    fn scheduler_skips_early_calls_and_checks_only_completed_jobs() {
        let integrity = SessionIntegrity::new();
        let mut simulator = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        simulator.set_integrity(integrity.clone());
        simulator.advance(1.0, idle()).unwrap();
        let skipped = simulator.advance(1.005, idle()).unwrap();
        assert_eq!(skipped.fixed_steps, 0);
        assert_eq!(skipped.simulated_seconds, 0.0);
        assert_eq!(simulator.job_report()["job_scheduler"]["admitted_jobs"], 1);
        assert_eq!(
            simulator.job_report()["job_statistics"]["completed_jobs"],
            1
        );
        assert_eq!(
            integrity.report()["physics_comparison_checks"]["physics_gravity_consistency"],
            1
        );

        simulator.advance(1.02, idle()).unwrap();
        assert_eq!(simulator.job_report()["job_scheduler"]["admitted_jobs"], 2);
        assert_eq!(
            simulator.job_report()["job_statistics"]["completed_jobs"],
            2
        );
        assert_eq!(integrity.wire_status(), Ok(0));
        for producer in [
            "physics_interval_smoothing",
            "physics_gravity_consistency",
            "physics_scheduler_mode",
            "physics_world_bounds",
        ] {
            assert_eq!(integrity.report()["physics_comparison_checks"][producer], 2);
        }
    }

    #[test]
    fn physics_configuration_mismatches_are_sticky_and_not_repaired() {
        let integrity = SessionIntegrity::new();
        let mut gravity = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        gravity.set_integrity(integrity.clone());
        gravity.stepper.gravity = 25.0;
        gravity.advance(1.0, idle()).unwrap();
        assert_eq!(gravity.stepper.gravity, 25.0);
        assert_eq!(integrity.wire_status(), Ok(0x80));
        gravity.stepper.gravity = gravity.gravity;
        gravity.advance(1.1, idle()).unwrap();
        assert_eq!(integrity.wire_status(), Ok(0x80));

        let integrity = SessionIntegrity::new();
        let mut smoothing = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        smoothing.set_integrity(integrity.clone());
        smoothing.job_statistics.smoothing = 0.2;
        smoothing.advance(1.0, idle()).unwrap();
        assert_eq!(smoothing.job_statistics.smoothing, 0.2);
        assert_eq!(integrity.wire_status(), Ok(0x80));

        let integrity = SessionIntegrity::new();
        let mut bounds = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        bounds.set_integrity(integrity.clone());
        bounds.job_statistics.world_bounds[0] = 0.0;
        bounds.advance(1.0, idle()).unwrap();
        assert_eq!(integrity.wire_status(), Ok(0x80));

        let integrity = SessionIntegrity::new();
        let mut scheduler = LivePhysicsSimulator::from_received(snapshot()).unwrap();
        scheduler.set_integrity(integrity.clone());
        scheduler.job_scheduler.configured_interval_enabled = false;
        scheduler.advance(1.0, idle()).unwrap();
        assert!(!scheduler.job_scheduler.configured_interval_enabled);
        assert_eq!(integrity.wire_status(), Ok(0x20_0000));
    }

    #[test]
    fn job_statistics_use_native_average_recurrence_and_first_sample_rule() {
        let mut statistics = PhysicsJobStatistics::default();
        assert_eq!(statistics.report()["interval_samples"], 0);
        for now in [1.0, 1.1, 1.3, 1.6] {
            statistics.completed(now, None);
        }
        let report = statistics.report();
        assert_eq!(report["completed_jobs"], 4);
        assert_eq!(report["interval_samples"], 3);
        assert!((report["last_interval_seconds"].as_f64().unwrap() - 0.3).abs() < 1.0e-12);
        assert!((report["mean_interval_seconds"].as_f64().unwrap() - 0.11475).abs() < 1.0e-12);
        assert!(
            (report["interval_variance_seconds_squared"]
                .as_f64()
                .unwrap()
                - 0.002144565625)
                .abs()
                < 1.0e-12
        );
    }

    #[test]
    fn cached_colliders_match_fresh_snapshots_and_reuse_arc_across_60hz_substeps() {
        let mut source = received_world(7.0).to_snapshot();
        {
            let nodes = source["nodes"].as_array_mut().unwrap();
            nodes.push(serde_json::json!({
                "id":"1:99",
                "class_name":"Terrain",
                "parent":"1:4",
                "properties":{"Size":{"$vector3":[4096,64,4096]},"NetworkOwnerV3":1}
            }));
            for idx in 0..80_u32 {
                let x = (idx as f64) * 18.0 - 200.0;
                let z = ((idx % 8) as f64) * 18.0 - 60.0;
                nodes.push(serde_json::json!({
                    "id":format!("1:{}", 200 + idx),
                    "class_name":"Part",
                    "parent":"1:4",
                    "properties":{
                        "Anchored":true,
                        "CanCollide":true,
                        "Size":{"$vector3":[16,2,16]},
                        "CFrame":{"position":[x,-1.0,z],"rotation_id":2}
                    }
                }));
            }
        }
        let world = rove_client_core::world::WorldStore::from_snapshot(&source).unwrap();
        let view = world.view();
        let parents = test_parents();
        let uncached_initial = received_snapshot(&view, &parents, "1:2", 42, 7, true, 1.0).unwrap();
        assert!(uncached_initial.surfaces.len() > NEARBY_COLLIDER_THRESHOLD);
        let mut uncached_sim = LivePhysicsSimulator::from_received(uncached_initial).unwrap();
        // Force uncached_sim to evaluate against all colliders without windowing by comparison:
        let full_surfaces = uncached_sim.surfaces.as_ref().to_vec();

        let mut prediction = LocalPrediction::default();
        let move_intent = [serde_json::json!({
            "sequence":1,"kind":"Move","instance_id":"1:5",
            "vector":[1,0,0.25],"relative_to_camera":false
        })];
        let first_cached = prediction
            .advance(&view, &parents, "1:2", 42, 7, true, &move_intent, 1.0)
            .unwrap()
            .unwrap();
        let first_ref = uncached_sim
            .advance_with_policy(
                1.0,
                MovementIntent {
                    direction: [1.0, 0.0, 0.25],
                },
                true,
            )
            .unwrap();
        assert_eq!(first_cached.position, first_ref.position);
        assert_eq!(prediction.collider_builds, 1);
        let initial_arc = Arc::clone(&prediction.geometry);
        assert!(Arc::ptr_eq(
            &initial_arc,
            &prediction.simulator.as_ref().unwrap().surfaces
        ));

        // Step across >120 60Hz ticks (crossing local spatial windows) with unchanged world sequence.
        let mut stepper_ref = PhysicsStepper::new(196.2, 512.0, 1.0 / 240.0, 64).unwrap();
        let mut state_ref = uncached_sim.state;
        for tick in 1..=120_u32 {
            let now = 1.0 + (tick as f64) / 60.0;
            let cached_frame = prediction
                .advance(&view, &parents, "1:2", 42, 7, true, &[], now)
                .unwrap()
                .unwrap();
            let dir = crate::movement_math::horizontal_input([1.0, 0.0, 0.25]);
            state_ref.velocity[0] = dir[0] * 16.0;
            state_ref.velocity[2] = dir[2] * 16.0;
            let prev = 1.0 + ((tick - 1) as f64) / 60.0;
            let report = stepper_ref
                .step(&mut state_ref, (now - prev).min(MAX_DELTA_SECONDS), &full_surfaces)
                .unwrap();
            assert_eq!(cached_frame.position, state_ref.center);
            assert_eq!(cached_frame.velocity, state_ref.velocity);
            assert_eq!(cached_frame.grounded, state_ref.grounded);
            assert_eq!(cached_frame.fixed_steps, report.fixed_steps);
            assert_eq!(cached_frame.ground_contacts, report.contacts);
        }
        assert_eq!(prediction.collider_builds, 1);
        assert!(Arc::ptr_eq(
            &initial_arc,
            &prediction.simulator.as_ref().unwrap().surfaces
        ));
    }

    #[test]
    fn collider_cache_invalidates_on_world_sequence_binding_and_overlay_changes() {
        let mut world = received_world(7.0);
        let parents = test_parents();
        let mut prediction = LocalPrediction::default();
        let move_intent = [serde_json::json!({
            "sequence":1,"kind":"Move","instance_id":"1:5",
            "vector":[1,0,0],"relative_to_camera":false
        })];
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &move_intent, 1.0)
            .unwrap();
        assert_eq!(prediction.collider_builds, 1);
        assert_eq!(prediction.report()["ground_collider_count"], 1);

        // Multiple 60Hz ticks at the same world sequence do not rebuild colliders.
        for tick in 1..=5_u32 {
            prediction
                .advance(
                    &world.view(),
                    &parents,
                    "1:2",
                    42,
                    7,
                    true,
                    &[],
                    1.0 + (tick as f64) / 60.0,
                )
                .unwrap();
        }
        assert_eq!(prediction.collider_builds, 1);

        // Advancing world sequence (< 0.5s later) immediately invalidates & rebuilds colliders.
        world
            .apply_delta(&serde_json::json!({
                "version":1,"delta":true,"sequence":11,"actions":[
                    {"kind":"create","sequence":11,"node":{
                        "id":"1:88","class_name":"Part","parent":"1:4",
                        "properties":{
                            "Anchored":true,"CanCollide":true,
                            "Size":{"$vector3":[40,1,40]},
                            "CFrame":{"position":[25,-0.5,0],"rotation_id":2}
                        }
                    }}
                ]
            }))
            .unwrap();
        prediction
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.12)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.collider_builds, 2);
        assert_eq!(prediction.report()["ground_collider_count"], 2);

        // Changing client_scope (world_generation) invalidates cached colliders immediately.
        let mut world_gen_8 = received_world(8.0);
        let _ = prediction
            .advance(&world_gen_8.view(), &parents, "1:2", 42, 8, true, &[], 1.15)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.collider_builds, 3);
        assert_eq!(prediction.report()["ground_collider_count"], 1);

        // Mutating a WorldView overlay without changing sequence bypasses the base world cache.
        let mut overlay = world_gen_8.view();
        overlay
            .set_property("1:6", "NetworkOwnerV3", serde_json::json!(99))
            .unwrap();
        assert!(prediction
            .advance(&overlay, &parents, "1:2", 42, 8, true, &[], 1.18)
            .unwrap()
            .is_none());

        // Removing the floor collider on sequence advance updates collider count to 0.
        world_gen_8
            .apply_delta(&serde_json::json!({
                "version":1,"delta":true,"sequence":11,"actions":[
                    {"kind":"remove","sequence":11,"id":"1:7"}
                ]
            }))
            .unwrap();
        prediction
            .advance(&world_gen_8.view(), &parents, "1:2", 42, 8, true, &[], 1.20)
            .unwrap()
            .unwrap();
        assert_eq!(prediction.report()["ground_collider_count"], 0);
    }

    #[test]
    fn decodes_all_24_axis_aligned_orientations_and_supports_rotated_floors() {
        let mut valid_selectors = Vec::new();
        for selector in 1..=36_u64 {
            if let Some(matrix) = cframe_selector_matrix(selector) {
                assert!(crate::physics_sender::validate_rotation(matrix));
                valid_selectors.push(selector);
            }
        }
        assert_eq!(valid_selectors.len(), 24);
        assert_eq!(cframe_selector_matrix(2), Some(crate::physics_sender::IDENTITY));
        for pv_sel in 1..=24_u64 {
            let matrix = pv_selector_matrix(pv_sel).unwrap();
            assert!(crate::physics_sender::validate_rotation(matrix));
        }
        assert_eq!(pv_selector_matrix(1), Some(crate::physics_sender::IDENTITY));

        // SpawnLocation of local Size [1, 40, 20] rotated 90 deg about Z (`rotation_id: 7`,
        // first=+Y, second=+X, cross=-Z) becomes a flat horizontal floor of world extent [40, 1, 20]!
        let mut source = received_world(7.0).to_snapshot();
        for node in source["nodes"].as_array_mut().unwrap() {
            if node["id"] == "1:6" {
                node["properties"]["CFrame"] =
                    serde_json::json!({"position":[0,4,0],"rotation_id":17});
            }
            if node["id"] == "1:7" {
                node["properties"]["Size"] = serde_json::json!({"$vector3":[1,40,20]});
                node["properties"]["CFrame"] =
                    serde_json::json!({"position":[0,-0.5,0],"rotation_id":7});
            }
        }
        let world = rove_client_core::world::WorldStore::from_snapshot(&source).unwrap();
        let snap = received_snapshot(&world.view(), &test_parents(), "1:2", 42, 7, true, 1.0)
            .expect("rotated SpawnLocation snapshot");
        assert_eq!(
            snap.surfaces,
            vec![Aabb::new([-20.0, -1.0, -10.0], [20.0, 0.0, 10.0]).unwrap()]
        );

        let mut prediction = LocalPrediction::default();
        let first = prediction
            .advance(&world.view(), &test_parents(), "1:2", 42, 7, true, &[], 1.0)
            .unwrap()
            .unwrap();
        assert_eq!(first.rotation, cframe_selector_matrix(17).unwrap());
        let settled = prediction
            .advance(&world.view(), &test_parents(), "1:2", 42, 7, true, &[], 1.25)
            .unwrap()
            .unwrap();
        assert!(settled.grounded);
        assert!((settled.position[1] - 2.0).abs() < 1e-5);

        // MoveToState::resolve also decodes non-identity rotation_id on target BaseParts.
        let rel = MoveToState {
            target: [1.0, 2.0, 3.0],
            part: Some("1:7".into()),
            local: None,
            started_at: 1.0,
            sequence: 1,
        };
        let rot7 = cframe_selector_matrix(7).unwrap();
        let expected_goal: [f64; 3] = std::array::from_fn(|i| {
            [0.0, -0.5, 0.0][i]
                + (0..3)
                    .map(|j| rot7[i * 3 + j] * [1.0, 2.0, 3.0][j])
                    .sum::<f64>()
        });
        assert_eq!(
            rel.resolve(&world.view(), &test_parents(), "1:4"),
            Some(expected_goal)
        );
    }

    #[test]
    fn r6_torso_and_upper_torso_fallback_resolve_without_humanoid_root_part() {
        for root_name in ["Torso", "UpperTorso"] {
            let world = rove_client_core::world::WorldStore::from_snapshot(&serde_json::json!({
                "version":1,"sequence":5,"nodes":[
                    {"id":"1:1","class_name":"Players","parent":null,"properties":{}},
                    {"id":"1:2","class_name":"Player","parent":"1:1","properties":{
                        "UserId":42,"Character":{"$ref":"1:3"}}},
                    {"id":"1:3","class_name":"Model","parent":"1:4","properties":{}},
                    {"id":"1:4","class_name":"Workspace","parent":null,"properties":{}},
                    {"id":"1:5","class_name":"Humanoid","parent":"1:3","received_creation_complete":true,"properties":{}},
                    {"id":"1:6","class_name":"Part","name":root_name,"parent":"1:3","received_creation_complete":true,"properties":{
                        "CFrame":{"position":[0,3,0],"rotation_id":2},
                        "Size":{"$vector3":[2,2,1]},
                        "NetworkOwnerV3":7}},
                    {"id":"1:8","class_name":"Part","name":"Left Leg","parent":"1:3","received_creation_complete":true,"properties":{
                        "Size":{"$vector3":[1,2,1]}}},
                    {"id":"1:7","class_name":"SpawnLocation","parent":"1:4","received_creation_complete":true,"properties":{
                        "Anchored":true,"Size":{"$vector3":[20,1,20]},
                        "CFrame":{"position":[0,-0.5,0],"rotation_id":2}}}
                ]
            }))
            .unwrap();
            let mut prediction = LocalPrediction::default();
            let frame = prediction
                .advance(&world.view(), &test_parents(), "1:2", 42, 7, true, &[], 1.0)
                .unwrap()
                .expect(root_name);
            assert_eq!(frame.binding.root_part_id, (1u64 << 32) | 6);
            assert!(frame.grounded);
            assert!((prediction.report()["gravity"].as_f64().unwrap() - 196.2).abs() < 1e-9);
        }
    }

    #[test]
    fn full_humanoid_states_flying_zero_gravity_and_body_mover_velocity_work() {
        let world = received_world(7.0);
        let parents = test_parents();
        let mut prediction = LocalPrediction::default();

        // Exercise SetStateEnabled & ChangeState across the full HumanoidStateType set.
        let mut seq = 0u64;
        for (val, name) in [
            (0, "FallingDown"),
            (1, "Ragdoll"),
            (2, "GettingUp"),
            (3, "Jumping"),
            (4, "Swimming"),
            (5, "Freefall"),
            (7, "Landed"),
            (10, "RunningNoPhysics"),
            (11, "StrafingNoPhysics"),
            (12, "Climbing"),
            (13, "Seated"),
            (14, "PlatformStanding"),
            (15, "Dead"),
            (18, "None"),
            (8, "Running"),
        ] {
            seq += 1;
            let enable = serde_json::json!({
                "sequence":seq,"kind":"SetStateEnabled","instance_id":"1:5",
                "state":name,"state_value":val,"enabled":true
            });
            seq += 1;
            let change = serde_json::json!({
                "sequence":seq,"kind":"ChangeState","instance_id":"1:5",
                "state":name,"state_value":val
            });
            prediction
                .advance(&world.view(), &parents, "1:2", 42, 7, true, &[enable, change], 1.0 + (seq as f64) * 0.001)
                .unwrap();
        }
        assert_eq!(prediction.report()["accepted_state_changes"], 15);
        assert_eq!(prediction.report()["rejected_intents"], 0);

        // Flying (6) suppresses gravity pull and reports Flying state feedback.
        let mut fly_pred = LocalPrediction::default();
        let fly_intents = [
            serde_json::json!({
                "sequence":1,"kind":"ChangeState","instance_id":"1:5",
                "state":"Flying","state_value":6
            }),
            serde_json::json!({
                "sequence":2,"kind":"AssemblyLinearVelocity","instance_id":"1:6",
                "root_id":"1:6","player_id":"1:2","character_id":"1:3",
                "vector":[10.0,20.0,-4.0]
            }),
        ];
        fly_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &fly_intents, 1.0)
            .unwrap()
            .unwrap();
        let flying_frame = fly_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.1)
            .unwrap()
            .unwrap();
        assert!((flying_frame.position[0] - 1.0).abs() < 1e-5);
        assert!((flying_frame.position[1] - 4.0).abs() < 1e-5);
        assert!((flying_frame.position[2] + 0.4).abs() < 1e-5);
        assert_eq!(flying_frame.velocity, [10.0, 20.0, -4.0]);
        assert_eq!(fly_pred.feedback().unwrap()["state"]["name"], "Flying");
        assert_eq!(fly_pred.feedback().unwrap()["state"]["value"], 6);

        // Hovering in Flying with zero velocity maintains altitude with zero gravity sag.
        let stop_vel = [serde_json::json!({
            "sequence":3,"kind":"AssemblyLinearVelocity","instance_id":"1:6",
            "root_id":"1:6","player_id":"1:2","character_id":"1:3",
            "vector":[0.0,0.0,0.0]
        })];
        let hover1 = fly_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &stop_vel, 1.2)
            .unwrap()
            .unwrap();
        let hover2 = fly_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.35)
            .unwrap()
            .unwrap();
        assert!((hover2.position[1] - hover1.position[1]).abs() < 1e-9);

        // Sustained BodyMoverVelocity overrides velocity & suppresses gravity until cleared (null).
        let mut mover_pred = LocalPrediction::default();
        let mover_on = [serde_json::json!({
            "sequence":1,"kind":"BodyMoverVelocity",
            "root_id":"1:6","player_id":"1:2","character_id":"1:3",
            "velocity":[12.0,30.0,0.0]
        })];
        mover_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &mover_on, 1.0)
            .unwrap()
            .unwrap();
        let m1 = mover_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.1)
            .unwrap()
            .unwrap();
        let m2 = mover_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.2)
            .unwrap()
            .unwrap();
        assert!((m1.position[1] - 5.0).abs() < 1e-5);
        assert!((m2.position[1] - 8.0).abs() < 1e-5);
        assert_eq!(m2.velocity, [12.0, 30.0, 0.0]);

        // Clearing BodyMoverVelocity with null restores gravity pull immediately.
        let mover_off = [serde_json::json!({
            "sequence":2,"kind":"BodyMoverVelocity",
            "root_id":"1:6","player_id":"1:2","character_id":"1:3",
            "velocity":null
        })];
        mover_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &mover_off, 1.22)
            .unwrap()
            .unwrap();
        let falling = mover_pred
            .advance(&world.view(), &parents, "1:2", 42, 7, true, &[], 1.32)
            .unwrap()
            .unwrap();
        assert!(falling.velocity[1] < -10.0);
        assert!(mover_pred.report()["mover_velocity"].is_null());
    }
}
