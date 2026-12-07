#![cfg_attr(not(target_os = "macos"), allow(dead_code))]

use crate::{
    capabilities::resolve_macos_plan_with_readiness,
    core::{
        manager::{
            BoundaryKind, InputStatusHandle, ManagerError, MultiInputManager,
            NativeTreeMixTopology, PassThroughStage, SessionBoundary, StorageBudget,
            default_block_frames_for_rate,
        },
        ordering::{self, Failure, Overflow, Stop},
        planner::{CapturePlanReport, CaptureRequest},
        reads::{Cancellation, PartialReason, ReadError, ReadResult},
        routing::RouteRollbackGuard,
        schema::{
            BackendId, ByteOrder, CaptureTarget, Channel, CombineResolution, DefaultDeviceMode,
            Format, Layout, MembershipDescriptor, MixedBlockMetadata, OnFormatChange, OnRootExit,
            ParticipationState, SampleType, TargetKind,
        },
        stream_runtime::{CallerWait, EndReason, SessionSubscription},
        traits::{
            AudioStreamBackend, CapabilityError, CaptureManagerBackend, DefaultEndpointObserver,
            TimingRequirement, TopologyControllerBackend,
        },
    },
    coreaudio_stream::{
        MAX_FRAMES_PER_SLOT, PlatformTopologyController,
        open_coreaudio_input_point_with_auth_override, open_coreaudio_tap_point,
        reconcile_target_audio_objects, start_coreaudio_topology_controller,
    },
    discovery::{
        PlatformDefaultInputObserver, PlatformDefaultOutputObserver,
        query_macos_default_input_uid_now, query_macos_default_output_uid_now,
    },
    proc_info::{inspect_bsd_process, inspect_process_executable},
    sck_stream::{PlatformStream, open_sck_app_point},
};
use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

struct MacMixInput {
    target_idx: usize,
    stream: PlatformStream,
    subscription: Option<SessionSubscription>,
    last_active: Option<Instant>,
    eof: bool,
}

#[allow(clippy::large_enum_variant)]
enum PlatformExecutionEngine {
    PassThrough {
        stream: Option<PlatformStream>,
        post_stage: Option<Box<PassThroughStage>>,
        topology: Option<PlatformTopologyController>,
    },
    SoftwareMix {
        block_frames: usize,
        multi: MultiInputManager,
        inputs: Vec<MacMixInput>,
        sub_topologies: Vec<(usize, PlatformTopologyController)>,
        in_bytes_scratch: Vec<u8>,
    },
}

fn build_passthrough_stage(
    request: &CaptureRequest,
    stream: &PlatformStream,
    budget: &StorageBudget,
) -> Result<Option<Box<PassThroughStage>>, CapabilityError> {
    if !request.needs_post_output_stage() {
        return Ok(None);
    }
    let mut stage = PassThroughStage::new(
        request,
        stream.format().clone(),
        MAX_FRAMES_PER_SLOT,
        budget,
    )
    .map_err(CapabilityError::from)?;
    stage
        .bind_stream_ready(stream.ready_signal())
        .map_err(CapabilityError::from)?;
    Ok(Some(Box::new(stage)))
}

fn subscribe_mac_inputs(multi: &MultiInputManager, inputs: &mut [MacMixInput]) {
    let notifier = multi.session_notifier();
    for inp in inputs {
        inp.subscription = None;
        inp.subscription = notifier.subscribe(inp.stream.ready_signal()).ok();
    }
}

type MacReadinessTuple = (
    (u32, u32, u32),
    Result<(), CapabilityError>,
    Result<(), CapabilityError>,
    Result<(), CapabilityError>,
);

fn probe_macos_readiness() -> MacReadinessTuple {
    #[cfg(target_os = "macos")]
    {
        let os_ver = crate::native_bridge::os_version();
        let ca_tap = crate::native_bridge::list_coreaudio_output_devices().map(|_| ());
        let ca_in = crate::native_bridge::list_coreaudio_input_devices().map(|_| ());
        let sck = if crate::native_bridge::sck_preflight_granted() {
            Ok(())
        } else {
            Err(CapabilityError::PermissionDenied)
        };
        (os_ver, ca_tap, ca_in, sck)
    }
    #[cfg(not(target_os = "macos"))]
    {
        (
            (15, 7, 9),
            Err(CapabilityError::ServerUnavailable),
            Err(CapabilityError::ServerUnavailable),
            Err(CapabilityError::ServerUnavailable),
        )
    }
}

fn validate_macos_process_targets(targets: &[CaptureTarget]) -> Result<(), CapabilityError> {
    if targets.is_empty() {
        return Err(CapabilityError::InvalidTarget);
    }
    for target in targets {
        target.validate()?;
        if matches!(target.kind(), TargetKind::Process | TargetKind::Application) {
            let pid = target.pid().ok_or(CapabilityError::InvalidTarget)?;
            let expected_gen = target
                .process_start_time()
                .ok_or(CapabilityError::InvalidTarget)?;
            let rec = inspect_bsd_process(pid)?;
            if expected_gen != 0 && rec.start_time_us != expected_gen {
                return Err(CapabilityError::PidReused);
            }
        }
    }
    Ok(())
}

fn resolve_pinned_mac_target(
    target: &mut CaptureTarget,
    default_out_uid: Option<&str>,
    default_in_uid: Option<&str>,
) {
    *target = target.resolve_pinned_endpoint(default_out_uid, default_in_uid);
}

fn lower_target_for_backend(target: &CaptureTarget, backend: BackendId) -> CaptureTarget {
    if backend == BackendId::CoreAudio && target.kind() == TargetKind::Application {
        target.lower_to_process().unwrap_or_else(|_| target.clone())
    } else {
        target.clone()
    }
}

fn fallback_working_format() -> Result<Arc<Format>, CapabilityError> {
    Format::new(
        SampleType::F32,
        ByteOrder::Little,
        48_000,
        2,
        Layout::Known(Arc::from([Channel::FrontLeft, Channel::FrontRight])),
    )
    .map(Arc::new)
    .map_err(|_| CapabilityError::UnsupportedFormat)
}

fn build_software_mix_multi(
    request: CaptureRequest,
    per_input_formats: Vec<(BackendId, Arc<Format>)>,
    budget: StorageBudget,
) -> Result<(usize, MultiInputManager), CapabilityError> {
    let fallback_fmt = fallback_working_format()?;
    let max_rate = per_input_formats
        .iter()
        .map(|(_, f)| f.rate())
        .max()
        .unwrap_or(fallback_fmt.rate());
    let init_block = default_block_frames_for_rate(max_rate, MAX_FRAMES_PER_SLOT);
    let mut multi = MultiInputManager::new_heterogeneous_with_budget(
        request.clone(),
        per_input_formats,
        init_block,
        MAX_FRAMES_PER_SLOT,
        budget,
    )
    .map_err(CapabilityError::from)?;
    let block_frames =
        default_block_frames_for_rate(multi.working_format().rate(), MAX_FRAMES_PER_SLOT);
    if block_frames != init_block {
        let per_in: Vec<(BackendId, Arc<Format>)> = multi
            .input_handles()
            .iter()
            .map(|h| (h.backend(), h.native_format().clone()))
            .collect();
        multi = MultiInputManager::new_heterogeneous_with_budget(
            request,
            per_in,
            block_frames,
            MAX_FRAMES_PER_SLOT,
            multi.storage_budget().clone(),
        )
        .map_err(CapabilityError::from)?;
    }
    Ok((block_frames, multi))
}

#[allow(clippy::too_many_arguments)]
fn open_single_mac_target_stream(
    backend: BackendId,
    target: &CaptureTarget,
    default_out_uid: Option<&str>,
    default_in_uid: Option<&str>,
    auth_override: Option<i32>,
    allow_prompt: bool,
    max_native_graph_links: usize,
    overflow: Overflow,
    timing: TimingRequirement,
    budget: &StorageBudget,
    observed: bool,
) -> Result<(PlatformStream, Option<PlatformTopologyController>), CapabilityError> {
    let lowered = lower_target_for_backend(target, backend);
    match (backend, lowered.kind()) {
        (BackendId::CoreAudio, TargetKind::Device | TargetKind::DefaultOutput) => {
            let dev_uid = lowered
                .clean_device_id()
                .map(str::to_owned)
                .or_else(|| default_out_uid.map(str::to_owned));
            let stream = open_coreaudio_tap_point(
                Vec::new(),
                false,
                None,
                dev_uid,
                false,
                overflow,
                timing,
                budget,
                observed,
            )?;
            Ok((PlatformStream::CoreAudio(stream), None))
        }
        (BackendId::CoreAudio, TargetKind::InputDevice | TargetKind::DefaultInput) => {
            let src_uid = lowered
                .clean_device_id()
                .map(str::to_owned)
                .or_else(|| default_in_uid.map(str::to_owned));
            let stream = open_coreaudio_input_point_with_auth_override(
                src_uid,
                auth_override,
                allow_prompt,
                overflow,
                timing,
                budget,
                observed,
            )?;
            Ok((PlatformStream::CoreAudioInput(stream), None))
        }
        (BackendId::CoreAudio, TargetKind::Process | TargetKind::Application) => {
            let mut tmp_topo = NativeTreeMixTopology::new(max_native_graph_links.clamp(1, 256))
                .map_err(|_| CapabilityError::CapacityExceeded)?;
            let initial_objs =
                reconcile_target_audio_objects(std::slice::from_ref(&lowered), &mut tmp_topo)?;
            let root_id = lowered.process_identity();
            let stream = open_coreaudio_tap_point(
                initial_objs,
                true,
                root_id,
                None,
                false,
                overflow,
                timing,
                budget,
                observed,
            )?;
            let single_topo = match start_coreaudio_topology_controller(
                vec![lowered],
                max_native_graph_links,
                &stream,
            ) {
                Ok(t) => t,
                Err(err) => {
                    stream.stop(Stop::Abort);
                    let _ = stream.wait_cleanup(Duration::from_millis(500));
                    return Err(err);
                }
            };
            Ok((PlatformStream::CoreAudio(stream), Some(single_topo)))
        }
        (BackendId::ScreenCaptureKit, TargetKind::Application) => {
            let id = lowered
                .process_identity()
                .ok_or(CapabilityError::InvalidTarget)?;
            let stream = open_sck_app_point(id, false, overflow, timing, budget, observed)?;
            Ok((PlatformStream::ScreenCaptureKit(stream), None))
        }
        (BackendId::ScreenCaptureKit, _) => Err(CapabilityError::UnsupportedTargetKind),
        _ => Err(CapabilityError::InvalidBackend),
    }
}

pub struct PlatformManager {
    request: CaptureRequest,
    plan: CapturePlanReport,
    policy: Overflow,
    timing: TimingRequirement,
    budget: StorageBudget,
    cleanup_timeout: Duration,
    engine: PlatformExecutionEngine,
    route_guard: RouteRollbackGuard,
    default_cancel: Cancellation,
    last_metadata: Option<MixedBlockMetadata>,
    pending_boundary: Option<SessionBoundary>,
    opened_default_device: Option<String>,
    default_observer: Option<PlatformDefaultOutputObserver>,
    opened_default_input: Option<String>,
    default_input_observer: Option<PlatformDefaultInputObserver>,
    last_default_check: Instant,
    session_counter: u64,
    segment_counter: u64,
    stopped: bool,
    aborted: bool,
    terminal_error: Option<CapabilityError>,
    read_lock: Mutex<()>,
}

impl PlatformManager {
    #[allow(clippy::too_many_arguments)]
    fn open_impl(
        request: CaptureRequest,
        policy: Overflow,
        timing: TimingRequirement,
        observed: bool,
        auth_override: Option<i32>,
        default_in_uid_override: Option<&str>,
    ) -> Result<Self, CapabilityError> {
        let cleanup_timeout = Duration::from_nanos(request.budgets().cleanup_timeout_ns);
        if cleanup_timeout.is_zero() {
            return Err(CapabilityError::InvalidTarget);
        }

        validate_macos_process_targets(request.targets())?;

        let allow_prompt = request.permission_policy().allows_prompt();
        if allow_prompt
            && auth_override.is_none()
            && let Ok(req_kinds) =
                request.required_permission_kinds_for_os(crate::core::schema::PlatformOs::MacOs)
            && req_kinds.contains(&crate::core::schema::PermissionKind::ScreenRecording)
        {
            crate::permissions::maybe_auto_request_sck_permission(request.permission_policy());
        }

        let (os_ver, ca_tap_ready, ca_in_ready, sck_ready) = probe_macos_readiness();
        let initial_default_out = query_macos_default_output_uid_now();
        let initial_default_in = default_in_uid_override
            .map(str::to_owned)
            .or_else(query_macos_default_input_uid_now);

        let mut resolved_targets = request.targets().to_vec();
        for target in &mut resolved_targets {
            resolve_pinned_mac_target(
                target,
                initial_default_out.as_deref(),
                initial_default_in.as_deref(),
            );
        }
        let final_request = request.with_targets(resolved_targets);

        let plan = resolve_macos_plan_with_readiness(
            &final_request,
            timing,
            os_ver,
            ca_tap_ready,
            ca_in_ready,
            sck_ready,
        )?;

        let budget = StorageBudget::new(
            final_request.budgets().max_active_streams.max(2),
            final_request.budgets().max_total_pcm_memory,
        )
        .map_err(|_| CapabilityError::CapacityExceeded)?;
        let route_guard = RouteRollbackGuard::new(final_request.allow_reroute());

        let engine = match plan.combine_resolution {
            CombineResolution::PassThrough(b) => {
                let (stream, topology) = open_single_mac_target_stream(
                    b,
                    &final_request.targets()[0],
                    initial_default_out.as_deref(),
                    initial_default_in.as_deref(),
                    auth_override,
                    allow_prompt,
                    final_request.budgets().max_native_graph_links,
                    policy,
                    timing,
                    &budget,
                    observed,
                )?;
                let post_stage = match build_passthrough_stage(&final_request, &stream, &budget) {
                    Ok(st) => st,
                    Err(err) => {
                        if let Some(topo) = topology {
                            topo.shutdown();
                        }
                        stream.stop(Stop::Abort);
                        let _ = stream.wait_cleanup(cleanup_timeout);
                        return Err(err);
                    }
                };
                PlatformExecutionEngine::PassThrough {
                    stream: Some(stream),
                    post_stage,
                    topology,
                }
            }
            CombineResolution::SharedNativeGraphMix(BackendId::CoreAudio) => {
                let lowered_all: Vec<CaptureTarget> = final_request
                    .targets()
                    .iter()
                    .map(|t| lower_target_for_backend(t, BackendId::CoreAudio))
                    .collect();
                let mut tmp_topo = NativeTreeMixTopology::new(
                    final_request.budgets().max_native_graph_links.clamp(1, 256),
                )
                .map_err(|_| CapabilityError::CapacityExceeded)?;
                let initial_objs = reconcile_target_audio_objects(&lowered_all, &mut tmp_topo)?;
                let root_id = if lowered_all.len() == 1 {
                    lowered_all[0].process_identity()
                } else {
                    None
                };
                let stream = open_coreaudio_tap_point(
                    initial_objs,
                    true,
                    root_id,
                    None,
                    false,
                    policy,
                    timing,
                    &budget,
                    observed,
                )?;
                let topo = match start_coreaudio_topology_controller(
                    lowered_all,
                    final_request.budgets().max_native_graph_links,
                    &stream,
                ) {
                    Ok(t) => t,
                    Err(err) => {
                        stream.stop(Stop::Abort);
                        let _ = stream.wait_cleanup(cleanup_timeout);
                        return Err(err);
                    }
                };
                let pt_stream = PlatformStream::CoreAudio(stream);
                let post_stage = match build_passthrough_stage(&final_request, &pt_stream, &budget)
                {
                    Ok(st) => st,
                    Err(err) => {
                        topo.shutdown();
                        pt_stream.stop(Stop::Abort);
                        let _ = pt_stream.wait_cleanup(cleanup_timeout);
                        return Err(err);
                    }
                };
                PlatformExecutionEngine::PassThrough {
                    stream: Some(pt_stream),
                    post_stage,
                    topology: Some(topo),
                }
            }
            CombineResolution::SharedNativeGraphMix(_) => {
                return Err(CapabilityError::NotImplemented);
            }
            CombineResolution::CspaMixer => {
                let mut inputs = Vec::with_capacity(plan.target_plans.len());
                let mut sub_topologies = Vec::new();
                let mut per_input_formats = Vec::with_capacity(plan.target_plans.len());

                let open_outcome: Result<(), CapabilityError> = (|| {
                    for (t_idx, item) in plan.target_plans.iter().enumerate() {
                        let (stream, maybe_topo) = open_single_mac_target_stream(
                            item.resolved_backend,
                            &final_request.targets()[t_idx],
                            initial_default_out.as_deref(),
                            initial_default_in.as_deref(),
                            auth_override,
                            allow_prompt,
                            final_request.budgets().max_native_graph_links,
                            policy,
                            timing,
                            &budget,
                            observed,
                        )?;
                        per_input_formats.push((item.resolved_backend, stream.format().clone()));
                        if let Some(topo) = maybe_topo {
                            sub_topologies.push((t_idx, topo));
                        }
                        inputs.push(MacMixInput {
                            target_idx: t_idx,
                            stream,
                            subscription: None,
                            last_active: None,
                            eof: false,
                        });
                    }
                    Ok(())
                })();

                if let Err(err) = open_outcome {
                    for (_, topo) in sub_topologies {
                        topo.shutdown();
                    }
                    for inp in inputs {
                        inp.stream.stop(Stop::Abort);
                        let _ = inp.stream.wait_cleanup(cleanup_timeout);
                    }
                    return Err(err);
                }

                let (block_frames, multi) = match build_software_mix_multi(
                    final_request.clone(),
                    per_input_formats,
                    budget.clone(),
                ) {
                    Ok(pair) => pair,
                    Err(err) => {
                        for (_, topo) in sub_topologies {
                            topo.shutdown();
                        }
                        for inp in inputs {
                            inp.stream.stop(Stop::Abort);
                            let _ = inp.stream.wait_cleanup(cleanup_timeout);
                        }
                        return Err(err);
                    }
                };

                subscribe_mac_inputs(&multi, &mut inputs);

                let max_in_stride = inputs
                    .iter()
                    .map(|inp| inp.stream.format().bytes_per_frame())
                    .max()
                    .unwrap_or(8)
                    .max(8);

                PlatformExecutionEngine::SoftwareMix {
                    block_frames,
                    multi,
                    inputs,
                    sub_topologies,
                    in_bytes_scratch: vec![0u8; MAX_FRAMES_PER_SLOT * max_in_stride],
                }
            }
        };

        let has_follow_out = final_request.targets().iter().any(|t| {
            t.kind() == TargetKind::DefaultOutput
                && t.default_device_mode() == DefaultDeviceMode::Follow
        });
        let has_follow_in = default_in_uid_override.is_none()
            && final_request.targets().iter().any(|t| {
                t.kind() == TargetKind::DefaultInput
                    && t.default_device_mode() == DefaultDeviceMode::Follow
            });
        let default_observer = has_follow_out.then(PlatformDefaultOutputObserver::acquire);
        let default_input_observer = has_follow_in.then(PlatformDefaultInputObserver::acquire);

        Ok(Self {
            request: final_request,
            plan,
            policy,
            timing,
            budget,
            cleanup_timeout,
            engine,
            route_guard,
            default_cancel: Cancellation::default(),
            last_metadata: None,
            pending_boundary: None,
            opened_default_device: initial_default_out,
            default_observer,
            opened_default_input: initial_default_in,
            default_input_observer,
            last_default_check: Instant::now(),
            session_counter: 1,
            segment_counter: 1,
            stopped: false,
            aborted: false,
            terminal_error: None,
            read_lock: Mutex::new(()),
        })
    }

    pub fn budget(&self) -> &StorageBudget {
        &self.budget
    }

    pub fn route_guard_mut(&mut self) -> &mut RouteRollbackGuard {
        &mut self.route_guard
    }

    pub fn topology_controller(&self) -> Option<&PlatformTopologyController> {
        match &self.engine {
            PlatformExecutionEngine::PassThrough { topology, .. } => topology.as_ref(),
            PlatformExecutionEngine::SoftwareMix { .. } => None,
        }
    }

    #[cfg(any(test, feature = "native-tests"))]
    pub fn open_observed(request: CaptureRequest, observed: bool) -> Result<Self, CapabilityError> {
        Self::open_impl(
            request,
            Overflow::DropOldest,
            TimingRequirement::Raw,
            observed,
            None,
            None,
        )
    }

    #[cfg(any(test, feature = "native-tests"))]
    pub fn open_with_auth_override(
        request: CaptureRequest,
        observed: bool,
        auth_override: Option<i32>,
    ) -> Result<Self, CapabilityError> {
        Self::open_impl(
            request,
            Overflow::DropOldest,
            TimingRequirement::Raw,
            observed,
            auth_override,
            None,
        )
    }

    #[cfg(any(test, feature = "native-tests"))]
    pub fn open_with_default_input_override(
        request: CaptureRequest,
        default_in_uid_override: Option<&str>,
    ) -> Result<Self, CapabilityError> {
        Self::open_impl(
            request,
            Overflow::DropOldest,
            TimingRequirement::Raw,
            false,
            None,
            default_in_uid_override,
        )
    }

    #[cfg(any(test, feature = "native-tests"))]
    pub fn from_synthetic_streams(
        request: CaptureRequest,
        streams: Vec<(BackendId, PlatformStream)>,
        shared_budget: StorageBudget,
    ) -> Result<Self, CapabilityError> {
        if streams.is_empty() || streams.len() != request.targets().len() {
            return Err(CapabilityError::InvalidTarget);
        }
        let plan = resolve_macos_plan_with_readiness(
            &request,
            TimingRequirement::Raw,
            (15, 7, 9),
            Ok(()),
            Ok(()),
            Ok(()),
        )?;
        let cleanup_timeout = Duration::from_nanos(request.budgets().cleanup_timeout_ns);
        let route_guard = RouteRollbackGuard::new(request.allow_reroute());

        let engine = if matches!(
            plan.combine_resolution,
            CombineResolution::PassThrough(_) | CombineResolution::SharedNativeGraphMix(_)
        ) && streams.len() == 1
        {
            let mut it = streams.into_iter();
            let (_, s) = it.next().unwrap();
            let post_stage = match build_passthrough_stage(&request, &s, &shared_budget) {
                Ok(st) => st,
                Err(err) => {
                    s.stop(Stop::Abort);
                    let _ = s.wait_cleanup(cleanup_timeout);
                    return Err(err);
                }
            };
            PlatformExecutionEngine::PassThrough {
                stream: Some(s),
                post_stage,
                topology: None,
            }
        } else {
            let mut inputs = Vec::with_capacity(streams.len());
            let mut per_input = Vec::with_capacity(streams.len());
            for (idx, (b, s)) in streams.into_iter().enumerate() {
                per_input.push((b, s.format().clone()));
                inputs.push(MacMixInput {
                    target_idx: idx,
                    stream: s,
                    subscription: None,
                    last_active: None,
                    eof: false,
                });
            }
            let (block_frames, multi) =
                match build_software_mix_multi(request.clone(), per_input, shared_budget.clone()) {
                    Ok(pair) => pair,
                    Err(err) => {
                        for inp in inputs {
                            inp.stream.stop(Stop::Abort);
                            let _ = inp.stream.wait_cleanup(cleanup_timeout);
                        }
                        return Err(err);
                    }
                };
            subscribe_mac_inputs(&multi, &mut inputs);
            let max_in_stride = inputs
                .iter()
                .map(|inp| inp.stream.format().bytes_per_frame())
                .max()
                .unwrap_or(8)
                .max(8);
            PlatformExecutionEngine::SoftwareMix {
                block_frames,
                multi,
                inputs,
                sub_topologies: Vec::new(),
                in_bytes_scratch: vec![0u8; MAX_FRAMES_PER_SLOT * max_in_stride],
            }
        };

        Ok(Self {
            request,
            plan,
            policy: Overflow::DropOldest,
            timing: TimingRequirement::Raw,
            budget: shared_budget,
            cleanup_timeout,
            engine,
            route_guard,
            default_cancel: Cancellation::default(),
            last_metadata: None,
            pending_boundary: None,
            opened_default_device: None,
            default_observer: None,
            opened_default_input: None,
            default_input_observer: None,
            last_default_check: Instant::now(),
            session_counter: 1,
            segment_counter: 1,
            stopped: false,
            aborted: false,
            terminal_error: None,
            read_lock: Mutex::new(()),
        })
    }

    #[cfg(test)]
    fn apply_opened_default_stream_for_test(
        &mut self,
        expected_kind: TargetKind,
        next_stream: PlatformStream,
    ) -> Result<bool, CapabilityError> {
        let on_fmt = self.request.on_format_change();
        match &mut self.engine {
            PlatformExecutionEngine::PassThrough {
                stream, post_stage, ..
            } => {
                if self.request.targets().len() != 1
                    || self.request.targets()[0].kind() != expected_kind
                {
                    return Ok(false);
                }
                let prev_fmt = stream.as_ref().map(|s| s.format().clone());
                let next_fmt_raw = next_stream.format().clone();
                if on_fmt == OnFormatChange::Fail
                    && let Some(prev) = prev_fmt
                    && prev != next_fmt_raw
                {
                    next_stream.stop(Stop::Abort);
                    let _ = next_stream.wait_cleanup(self.cleanup_timeout);
                    return Err(CapabilityError::FormatChangeRejected);
                }
                if let Some(st) = post_stage.as_mut() {
                    st.detach_stream();
                }
                if let Some(old) = stream.take() {
                    old.stop(Stop::Drain);
                    let _ = old.wait_cleanup(self.cleanup_timeout);
                }
                if let Some(st) = post_stage.as_mut()
                    && let Err(err) = st
                        .reset_for_stream(next_stream.format().clone(), next_stream.ready_signal())
                {
                    next_stream.stop(Stop::Abort);
                    let _ = next_stream.wait_cleanup(self.cleanup_timeout);
                    return Err(CapabilityError::from(err));
                }
                let next_fmt = post_stage.as_ref().map_or_else(
                    || next_stream.format().clone(),
                    |st| st.output_format().clone(),
                );
                *stream = Some(next_stream);
                self.session_counter = self.session_counter.saturating_add(1);
                self.segment_counter = self.segment_counter.saturating_add(1);
                self.pending_boundary = Some(SessionBoundary {
                    session: self.session_counter,
                    segment: self.segment_counter,
                    kind: BoundaryKind::DeviceChanged,
                    format: next_fmt,
                    device_id: Some("synthetic-default".into()),
                    identity: None,
                });
                Ok(true)
            }
            PlatformExecutionEngine::SoftwareMix {
                block_frames,
                multi,
                inputs,
                in_bytes_scratch,
                ..
            } => {
                let Some(pos) = inputs.iter().position(|inp| {
                    self.request
                        .targets()
                        .get(inp.target_idx)
                        .is_some_and(|t| t.kind() == expected_kind)
                }) else {
                    return Ok(false);
                };
                let t_idx = inputs[pos].target_idx;
                let prev_fmt = inputs[pos].stream.format().clone();
                let next_fmt = next_stream.format().clone();
                if on_fmt == OnFormatChange::Fail && prev_fmt != next_fmt {
                    next_stream.stop(Stop::Abort);
                    let _ = next_stream.wait_cleanup(self.cleanup_timeout);
                    return Err(CapabilityError::FormatChangeRejected);
                }
                inputs[pos].subscription = None;
                let old = std::mem::replace(&mut inputs[pos].stream, next_stream);
                old.stop(Stop::Drain);
                let _ = old.wait_cleanup(self.cleanup_timeout);
                inputs[pos].last_active = None;
                inputs[pos].eof = false;

                let fallback_fmt = multi.working_format().clone();
                let per_input: Vec<(BackendId, Arc<Format>)> = (0..self.request.targets().len())
                    .map(|idx| {
                        let b = self.plan.target_plans[idx].resolved_backend;
                        let f = inputs
                            .iter()
                            .find(|i| i.target_idx == idx)
                            .map_or_else(|| fallback_fmt.clone(), |i| i.stream.format().clone());
                        (b, f)
                    })
                    .collect();
                match multi.reconfigure_targets_with_formats(
                    self.request.targets().to_vec(),
                    per_input.clone(),
                ) {
                    Ok(_) => {}
                    Err(ManagerError::WorkingFormatChanged) => {
                        for inp in inputs.iter_mut() {
                            inp.subscription = None;
                        }
                        let (new_bf, new_multi) = build_software_mix_multi(
                            self.request.clone(),
                            per_input,
                            self.budget.clone(),
                        )?;
                        *block_frames = new_bf;
                        *multi = new_multi;
                    }
                    Err(e) => return Err(CapabilityError::from(e)),
                }
                let max_in_stride = inputs
                    .iter()
                    .map(|i| i.stream.format().bytes_per_frame())
                    .max()
                    .unwrap_or(8)
                    .max(8);
                if in_bytes_scratch.len() < MAX_FRAMES_PER_SLOT * max_in_stride {
                    in_bytes_scratch.resize(MAX_FRAMES_PER_SLOT * max_in_stride, 0);
                }
                let _ = multi.set_input_state(t_idx, ParticipationState::Starting);
                subscribe_mac_inputs(multi, inputs);
                self.session_counter = self.session_counter.saturating_add(1);
                self.segment_counter = self.segment_counter.saturating_add(1);
                Ok(true)
            }
        }
    }

    fn refresh_default_observers(&mut self) {
        let has_follow_out = self.request.targets().iter().any(|t| {
            t.kind() == TargetKind::DefaultOutput
                && t.default_device_mode() == DefaultDeviceMode::Follow
        });
        if has_follow_out {
            if self.default_observer.is_none() {
                self.default_observer = Some(PlatformDefaultOutputObserver::acquire());
            }
        } else {
            self.default_observer = None;
        }

        let has_follow_in = self.request.targets().iter().any(|t| {
            t.kind() == TargetKind::DefaultInput
                && t.default_device_mode() == DefaultDeviceMode::Follow
        });
        if has_follow_in {
            if self.default_input_observer.is_none() {
                self.default_input_observer = Some(PlatformDefaultInputObserver::acquire());
            }
        } else {
            self.default_input_observer = None;
        }
    }

    fn update_targets_impl(
        &mut self,
        mut new_targets: Vec<CaptureTarget>,
    ) -> Result<u64, CapabilityError> {
        if self.stopped {
            return Err(CapabilityError::Stopped);
        }
        validate_macos_process_targets(&new_targets)?;

        let (os_ver, ca_tap_ready, ca_in_ready, sck_ready) = probe_macos_readiness();
        let cur_out = self
            .opened_default_device
            .clone()
            .or_else(query_macos_default_output_uid_now);
        let cur_in = self
            .opened_default_input
            .clone()
            .or_else(query_macos_default_input_uid_now);
        for target in &mut new_targets {
            resolve_pinned_mac_target(target, cur_out.as_deref(), cur_in.as_deref());
        }

        let candidate_req = self.request.clone().with_targets(new_targets.clone());
        let new_plan = resolve_macos_plan_with_readiness(
            &candidate_req,
            self.timing,
            os_ver,
            ca_tap_ready,
            ca_in_ready,
            sck_ready,
        )?;

        let new_is_ca_native_mix = matches!(
            new_plan.combine_resolution,
            CombineResolution::SharedNativeGraphMix(BackendId::CoreAudio)
        ) || (matches!(
            new_plan.combine_resolution,
            CombineResolution::PassThrough(BackendId::CoreAudio)
        ) && matches!(
            new_targets[0].kind(),
            TargetKind::Process | TargetKind::Application
        ));

        if let PlatformExecutionEngine::PassThrough {
            stream: Some(PlatformStream::CoreAudio(ca_stream)),
            topology: Some(topo),
            ..
        } = &mut self.engine
            && ca_stream.end_reason().is_none()
            && new_is_ca_native_mix
            && (self.request.targets()[0].gain() - new_targets[0].gain()).abs() <= 1e-6
        {
            let lowered_all: Vec<CaptureTarget> = new_targets
                .iter()
                .map(|t| lower_target_for_backend(t, BackendId::CoreAudio))
                .collect();
            let next_root = if lowered_all.len() == 1 {
                lowered_all[0].process_identity()
            } else {
                None
            };
            ca_stream.set_root_identity(next_root);
            topo.update_targets_with_stream(lowered_all, ca_stream)?;
            self.request = candidate_req;
            self.plan = new_plan;
            self.refresh_default_observers();
            self.segment_counter = self.segment_counter.saturating_add(1);
            return Ok(self.segment_counter);
        }

        if let PlatformExecutionEngine::SoftwareMix {
            block_frames,
            multi,
            inputs,
            sub_topologies,
            in_bytes_scratch,
            ..
        } = &mut self.engine
            && new_plan.combine_resolution == CombineResolution::CspaMixer
        {
            let old_targets = self.request.targets();
            let old_handles = multi.input_handles();
            let mut old_used = vec![false; old_targets.len()];
            let mut pre_mapping = Vec::with_capacity(new_targets.len());
            for (new_idx, nt) in new_targets.iter().enumerate() {
                let new_backend = new_plan.target_plans[new_idx].resolved_backend;
                let mut matched = None;
                for (old_idx, ot) in old_targets.iter().enumerate() {
                    let old_alive = old_handles
                        .get(old_idx)
                        .and_then(InputStatusHandle::snapshot)
                        .is_none_or(|s| {
                            !matches!(
                                s.participation_state,
                                ParticipationState::Exited | ParticipationState::Failed(_)
                            )
                        });
                    if !old_used[old_idx]
                        && old_alive
                        && self.plan.target_plans[old_idx].resolved_backend == new_backend
                        && ot.id() == nt.id()
                        && ot.scope() == nt.scope()
                    {
                        old_used[old_idx] = true;
                        matched = Some(old_idx);
                        break;
                    }
                }
                pre_mapping.push(matched);
            }

            let mut newly_opened: BTreeMap<
                usize,
                (PlatformStream, Option<PlatformTopologyController>),
            > = BTreeMap::new();
            for (new_idx, item) in new_plan.target_plans.iter().enumerate() {
                if pre_mapping[new_idx].is_some() {
                    continue;
                }
                let _ticket = multi
                    .acquire_pending_open()
                    .map_err(CapabilityError::from)?;
                match open_single_mac_target_stream(
                    item.resolved_backend,
                    &new_targets[new_idx],
                    cur_out.as_deref(),
                    cur_in.as_deref(),
                    None,
                    self.request.permission_policy().allows_prompt(),
                    self.request.budgets().max_native_graph_links,
                    self.policy,
                    self.timing,
                    multi.storage_budget(),
                    false,
                ) {
                    Ok(pair) => {
                        newly_opened.insert(new_idx, pair);
                    }
                    Err(err) => {
                        for (_, (s, t)) in newly_opened {
                            if let Some(tp) = t {
                                tp.shutdown();
                            }
                            s.stop(Stop::Abort);
                            let _ = s.wait_cleanup(self.cleanup_timeout);
                        }
                        return Err(err);
                    }
                }
            }

            let fallback_fmt = multi.working_format().clone();
            let mut new_per_input_formats = Vec::with_capacity(new_targets.len());
            let mut new_slot_active = vec![false; new_targets.len()];
            for (new_idx, item) in new_plan.target_plans.iter().enumerate() {
                if let Some(old_idx) = pre_mapping[new_idx] {
                    let old_fmt = inputs
                        .iter()
                        .find(|i| i.target_idx == old_idx)
                        .map(|i| i.stream.format().clone())
                        .or_else(|| {
                            multi
                                .input_handles()
                                .get(old_idx)
                                .map(|h| h.native_format().clone())
                        })
                        .unwrap_or_else(|| fallback_fmt.clone());
                    new_per_input_formats.push((item.resolved_backend, old_fmt));
                    new_slot_active[new_idx] =
                        inputs.iter().any(|i| i.target_idx == old_idx && !i.eof);
                } else if let Some((s, _)) = newly_opened.get(&new_idx) {
                    new_per_input_formats.push((item.resolved_backend, s.format().clone()));
                    new_slot_active[new_idx] = true;
                } else {
                    new_per_input_formats.push((item.resolved_backend, fallback_fmt.clone()));
                }
            }

            let mut format_promoted = false;
            let resolved_slot_map = match multi.reconfigure_targets_with_formats(
                new_targets.clone(),
                new_per_input_formats.clone(),
            ) {
                Ok(m) => m,
                Err(ManagerError::WorkingFormatChanged) => {
                    if self.request.on_format_change() == OnFormatChange::Fail {
                        for (_, (s, t)) in newly_opened {
                            if let Some(tp) = t {
                                tp.shutdown();
                            }
                            s.stop(Stop::Abort);
                            let _ = s.wait_cleanup(self.cleanup_timeout);
                        }
                        return Err(CapabilityError::FormatChangeRejected);
                    }
                    for inp in inputs.iter_mut() {
                        inp.subscription = None;
                    }
                    match build_software_mix_multi(
                        candidate_req.clone(),
                        new_per_input_formats,
                        self.budget.clone(),
                    ) {
                        Ok((new_bf, new_multi)) => {
                            *block_frames = new_bf;
                            *multi = new_multi;
                            self.session_counter = self.session_counter.saturating_add(1);
                            format_promoted = true;
                            pre_mapping
                        }
                        Err(err) => {
                            for (_, (s, t)) in newly_opened {
                                if let Some(tp) = t {
                                    tp.shutdown();
                                }
                                s.stop(Stop::Abort);
                                let _ = s.wait_cleanup(self.cleanup_timeout);
                            }
                            return Err(err);
                        }
                    }
                }
                Err(err) => {
                    for (_, (s, t)) in newly_opened {
                        if let Some(tp) = t {
                            tp.shutdown();
                        }
                        s.stop(Stop::Abort);
                        let _ = s.wait_cleanup(self.cleanup_timeout);
                    }
                    return Err(CapabilityError::from(err));
                }
            };

            let mut old_to_new: BTreeMap<usize, usize> = BTreeMap::new();
            for (new_idx, mapped_old) in resolved_slot_map.iter().enumerate() {
                if let Some(old_idx) = *mapped_old {
                    old_to_new.insert(old_idx, new_idx);
                }
            }

            let mut next_inputs = Vec::with_capacity(new_targets.len());
            for mut inp in inputs.drain(..) {
                if let Some(&new_idx) = old_to_new.get(&inp.target_idx) {
                    inp.target_idx = new_idx;
                    next_inputs.push(inp);
                } else {
                    inp.subscription = None;
                    inp.stream.stop(Stop::Drain);
                    let _ = inp.stream.wait_cleanup(self.cleanup_timeout);
                }
            }

            let mut next_topos = Vec::new();
            for (old_idx, topo) in sub_topologies.drain(..) {
                if let Some(&new_idx) = old_to_new.get(&old_idx) {
                    next_topos.push((new_idx, topo));
                } else {
                    topo.shutdown();
                }
            }

            for (new_idx, (stream, maybe_topo)) in newly_opened {
                if let Some(tp) = maybe_topo {
                    next_topos.push((new_idx, tp));
                }
                next_inputs.push(MacMixInput {
                    target_idx: new_idx,
                    stream,
                    subscription: None,
                    last_active: None,
                    eof: false,
                });
            }

            let _ = &new_slot_active;
            subscribe_mac_inputs(multi, &mut next_inputs);

            let max_in_stride = next_inputs
                .iter()
                .map(|inp| inp.stream.format().bytes_per_frame())
                .max()
                .unwrap_or(8)
                .max(8);
            if in_bytes_scratch.len() < MAX_FRAMES_PER_SLOT * max_in_stride {
                in_bytes_scratch.resize(MAX_FRAMES_PER_SLOT * max_in_stride, 0);
            }
            multi.clear_pending_output();
            *inputs = next_inputs;
            *sub_topologies = next_topos;
            let next_out_fmt = multi.output_format().clone();
            self.request = candidate_req;
            self.plan = new_plan;
            self.refresh_default_observers();
            self.segment_counter = self.segment_counter.saturating_add(1);
            if format_promoted {
                self.pending_boundary = Some(SessionBoundary {
                    session: self.session_counter,
                    segment: self.segment_counter,
                    kind: BoundaryKind::FormatChanged,
                    format: next_out_fmt,
                    device_id: None,
                    identity: None,
                });
            }
            return Ok(self.segment_counter);
        }

        let mut replacement =
            Self::open_impl(candidate_req, self.policy, self.timing, false, None, None)?;
        std::mem::swap(&mut self.engine, &mut replacement.engine);
        replacement.stop(Stop::Drain);
        let _ = replacement.wait_cleanup(self.cleanup_timeout);
        self.request = replacement.request.clone();
        self.plan = replacement.plan.clone();
        self.default_observer = replacement.default_observer.take();
        self.opened_default_device = replacement.opened_default_device.take();
        self.default_input_observer = replacement.default_input_observer.take();
        self.opened_default_input = replacement.opened_default_input.take();
        self.session_counter = self.session_counter.saturating_add(1);
        self.segment_counter = self.segment_counter.saturating_add(1);
        if let PlatformExecutionEngine::PassThrough {
            stream: Some(st),
            post_stage,
            ..
        } = &self.engine
        {
            let b_fmt = post_stage
                .as_ref()
                .map_or_else(|| st.format().clone(), |ps| ps.output_format().clone());
            self.pending_boundary = Some(SessionBoundary {
                session: self.session_counter,
                segment: self.segment_counter,
                kind: BoundaryKind::ConfigurationChanged,
                format: b_fmt,
                device_id: self
                    .request
                    .targets()
                    .first()
                    .and_then(|t| t.device_id().cloned()),
                identity: self
                    .request
                    .targets()
                    .first()
                    .and_then(CaptureTarget::process_identity),
            });
        }
        Ok(self.segment_counter)
    }

    fn reopen_relaunched_target_impl(
        &mut self,
        target_index: usize,
        new_pid: u32,
    ) -> Result<(), CapabilityError> {
        if self.stopped {
            return Err(CapabilityError::Stopped);
        }
        let Some(target) = self.request.targets().get(target_index) else {
            return Err(CapabilityError::InvalidTarget);
        };
        if !matches!(target.kind(), TargetKind::Process | TargetKind::Application) {
            return Err(CapabilityError::InvalidTarget);
        }
        let old_id = target
            .process_identity()
            .ok_or(CapabilityError::InvalidTarget)?;
        let (cand_id, cand_exe) = inspect_process_executable(new_pid)?;
        if cand_id == old_id || cand_id.generation <= old_id.generation {
            return Err(CapabilityError::PidReused);
        }
        if let Some(expected_exe) = target.executable_path()
            && expected_exe.as_ref() != cand_exe.as_str()
        {
            let same_canonical = std::fs::canonicalize(expected_exe.as_ref())
                .ok()
                .zip(std::fs::canonicalize(&cand_exe).ok())
                .is_some_and(|(a, b)| a == b);
            if !same_canonical {
                return Err(CapabilityError::InvalidTarget);
            }
        }
        let updated_target = target.clone().with_process_identity(cand_id)?;
        let mut next_targets = self.request.targets().to_vec();
        next_targets[target_index] = updated_target;
        let _ = self.update_targets_impl(next_targets)?;
        Ok(())
    }

    fn notify_default_flow_changed(
        &mut self,
        expected_kind: TargetKind,
        new_endpoint_opt: Option<&str>,
    ) -> Result<bool, CapabilityError> {
        if self.stopped {
            return Err(CapabilityError::Stopped);
        }
        let is_input = expected_kind == TargetKind::DefaultInput;
        let has_follow = self.request.targets().iter().any(|t| {
            t.kind() == expected_kind && t.default_device_mode() == DefaultDeviceMode::Follow
        });
        if !has_follow {
            return Ok(false);
        }

        let resolved_uid = match new_endpoint_opt {
            Some(explicit) if !explicit.is_empty() => explicit.to_owned(),
            _ => {
                if is_input {
                    query_macos_default_input_uid_now().ok_or(CapabilityError::DeviceUnavailable)?
                } else {
                    query_macos_default_output_uid_now()
                        .ok_or(CapabilityError::DeviceUnavailable)?
                }
            }
        };

        let on_fmt = self.request.on_format_change();
        match &mut self.engine {
            PlatformExecutionEngine::PassThrough {
                stream, post_stage, ..
            } => {
                if self.request.targets().len() != 1
                    || self.request.targets()[0].kind() != expected_kind
                {
                    return Ok(false);
                }
                if let Some(st) = post_stage.as_mut() {
                    st.detach_stream();
                }
                let prev_fmt = stream.as_ref().map(|s| s.format().clone());
                if let Some(old) = stream.take() {
                    old.stop(Stop::Drain);
                    let _ = old.wait_cleanup(self.cleanup_timeout);
                }

                let next_stream = if is_input {
                    PlatformStream::CoreAudioInput(open_coreaudio_input_point_with_auth_override(
                        Some(resolved_uid.clone()),
                        None,
                        self.request.permission_policy().allows_prompt(),
                        self.policy,
                        self.timing,
                        &self.budget,
                        false,
                    )?)
                } else {
                    PlatformStream::CoreAudio(open_coreaudio_tap_point(
                        Vec::new(),
                        false,
                        None,
                        Some(resolved_uid.clone()),
                        false,
                        self.policy,
                        self.timing,
                        &self.budget,
                        false,
                    )?)
                };

                let next_raw_format = next_stream.format().clone();
                if on_fmt == OnFormatChange::Fail
                    && let Some(prev) = prev_fmt
                    && prev != next_raw_format
                {
                    next_stream.stop(Stop::Abort);
                    let _ = next_stream.wait_cleanup(self.cleanup_timeout);
                    self.terminal_error = Some(CapabilityError::FormatChangeRejected);
                    return Err(CapabilityError::FormatChangeRejected);
                }
                if let Some(st) = post_stage.as_mut()
                    && let Err(err) =
                        st.reset_for_stream(next_raw_format, next_stream.ready_signal())
                {
                    next_stream.stop(Stop::Abort);
                    let _ = next_stream.wait_cleanup(self.cleanup_timeout);
                    let cap_err = CapabilityError::from(err);
                    self.terminal_error = Some(cap_err.clone());
                    return Err(cap_err);
                }
                let next_format = post_stage.as_ref().map_or_else(
                    || next_stream.format().clone(),
                    |st| st.output_format().clone(),
                );

                *stream = Some(next_stream);
                if is_input {
                    self.opened_default_input = Some(resolved_uid.clone());
                } else {
                    self.opened_default_device = Some(resolved_uid.clone());
                }
                self.session_counter = self.session_counter.saturating_add(1);
                self.segment_counter = self.segment_counter.saturating_add(1);
                self.pending_boundary = Some(SessionBoundary {
                    session: self.session_counter,
                    segment: self.segment_counter,
                    kind: BoundaryKind::DeviceChanged,
                    format: next_format,
                    device_id: Some(resolved_uid.into()),
                    identity: None,
                });
                Ok(true)
            }
            PlatformExecutionEngine::SoftwareMix {
                block_frames,
                multi,
                inputs,
                in_bytes_scratch,
                ..
            } => {
                let mut switched = false;
                let mut format_changed = false;
                for inp in inputs.iter_mut() {
                    let Some(target) = self.request.targets().get(inp.target_idx) else {
                        continue;
                    };
                    if target.kind() != expected_kind
                        || target.default_device_mode() != DefaultDeviceMode::Follow
                    {
                        continue;
                    }
                    let old_fmt = inp.stream.format().clone();
                    inp.subscription = None;
                    inp.stream.stop(Stop::Drain);
                    let _ = inp.stream.wait_cleanup(self.cleanup_timeout);

                    let next_stream = if is_input {
                        PlatformStream::CoreAudioInput(
                            open_coreaudio_input_point_with_auth_override(
                                Some(resolved_uid.clone()),
                                None,
                                self.request.permission_policy().allows_prompt(),
                                self.policy,
                                self.timing,
                                multi.storage_budget(),
                                false,
                            )?,
                        )
                    } else {
                        PlatformStream::CoreAudio(open_coreaudio_tap_point(
                            Vec::new(),
                            false,
                            None,
                            Some(resolved_uid.clone()),
                            false,
                            self.policy,
                            self.timing,
                            multi.storage_budget(),
                            false,
                        )?)
                    };
                    if next_stream.format() != &old_fmt {
                        if on_fmt == OnFormatChange::Fail {
                            next_stream.stop(Stop::Abort);
                            let _ = next_stream.wait_cleanup(self.cleanup_timeout);
                            self.terminal_error = Some(CapabilityError::FormatChangeRejected);
                            return Err(CapabilityError::FormatChangeRejected);
                        }
                        format_changed = true;
                    }
                    inp.stream = next_stream;
                    inp.last_active = None;
                    inp.eof = false;
                    let _ = multi.set_input_state(inp.target_idx, ParticipationState::Starting);
                    switched = true;
                }
                if switched {
                    let mut format_promoted = false;
                    if format_changed {
                        let fallback_fmt = multi.working_format().clone();
                        let mut per_input = Vec::with_capacity(self.request.targets().len());
                        for (t_idx, _) in self.request.targets().iter().enumerate() {
                            let b = self.plan.target_plans[t_idx].resolved_backend;
                            let f = inputs.iter().find(|i| i.target_idx == t_idx).map_or_else(
                                || fallback_fmt.clone(),
                                |i| i.stream.format().clone(),
                            );
                            per_input.push((b, f));
                        }
                        match multi.reconfigure_targets_with_formats(
                            self.request.targets().to_vec(),
                            per_input.clone(),
                        ) {
                            Ok(_) => {}
                            Err(ManagerError::WorkingFormatChanged) => {
                                for inp in inputs.iter_mut() {
                                    inp.subscription = None;
                                }
                                let (new_bf, new_multi) = build_software_mix_multi(
                                    self.request.clone(),
                                    per_input,
                                    self.budget.clone(),
                                )?;
                                *block_frames = new_bf;
                                *multi = new_multi;
                                self.session_counter = self.session_counter.saturating_add(1);
                                format_promoted = true;
                            }
                            Err(e) => return Err(CapabilityError::from(e)),
                        }
                        let max_in_stride = inputs
                            .iter()
                            .map(|i| i.stream.format().bytes_per_frame())
                            .max()
                            .unwrap_or(8)
                            .max(8);
                        if in_bytes_scratch.len() < MAX_FRAMES_PER_SLOT * max_in_stride {
                            in_bytes_scratch.resize(MAX_FRAMES_PER_SLOT * max_in_stride, 0);
                        }
                    }
                    subscribe_mac_inputs(multi, inputs);
                    if is_input {
                        self.opened_default_input = Some(resolved_uid);
                    } else {
                        self.opened_default_device = Some(resolved_uid);
                    }
                    self.segment_counter = self.segment_counter.saturating_add(1);
                    if format_promoted {
                        self.pending_boundary = Some(SessionBoundary {
                            session: self.session_counter,
                            segment: self.segment_counter,
                            kind: BoundaryKind::FormatChanged,
                            format: multi.output_format().clone(),
                            device_id: None,
                            identity: None,
                        });
                    }
                }
                Ok(switched)
            }
        }
    }

    fn poll_default_device_follow(&mut self) {
        if (self.default_observer.is_none() && self.default_input_observer.is_none())
            || self.stopped
            || self.terminal_error.is_some()
            || self.pending_boundary.is_some()
            || self.last_default_check.elapsed() < Duration::from_millis(200)
        {
            return;
        }
        self.last_default_check = Instant::now();
        let next_out = self
            .default_observer
            .as_ref()
            .and_then(|obs| obs.changed_from(self.opened_default_device.as_deref()));
        if let Some(uid) = next_out {
            let _ = self.notify_default_flow_changed(TargetKind::DefaultOutput, Some(&uid));
        }
        let next_in = self
            .default_input_observer
            .as_ref()
            .and_then(|obs| obs.changed_from(self.opened_default_input.as_deref()));
        if let Some(uid) = next_in {
            let _ = self.notify_default_flow_changed(TargetKind::DefaultInput, Some(&uid));
        }
    }

    fn finish_eof_slot(
        target: &CaptureTarget,
        manager_stopped: bool,
        end_reason: Option<EndReason>,
        t_idx: usize,
        now_ns: u64,
        multi: &mut MultiInputManager,
    ) {
        let cur_state = multi
            .input_handles()
            .get(t_idx)
            .and_then(InputStatusHandle::snapshot)
            .map(|s| s.participation_state);
        if matches!(
            cur_state,
            Some(ParticipationState::Exited | ParticipationState::Failed(_))
        ) {
            return;
        }
        let is_proc = matches!(target.kind(), TargetKind::Process | TargetKind::Application);
        let root_dead = is_proc
            && (end_reason == Some(EndReason::TargetExited)
                || target.pid().is_some_and(|pid| {
                    let expected_gen = target.process_start_time().unwrap_or(0);
                    match inspect_bsd_process(pid) {
                        Ok(rec) => expected_gen != 0 && rec.start_time_us != expected_gen,
                        Err(_) => true,
                    }
                }));
        if manager_stopped || !is_proc || (root_dead && target.on_root_exit() == OnRootExit::Stop) {
            let _ = multi.set_input_state(t_idx, ParticipationState::Exited);
        } else if root_dead && let OnRootExit::Wait { wait_timeout_ns } = target.on_root_exit() {
            if cur_state != Some(ParticipationState::WaitingRelaunch) {
                let _ = multi.set_input_state(t_idx, ParticipationState::WaitingRelaunch);
                let _ = multi
                    .set_relaunch_deadline_ns(t_idx, Some(now_ns.saturating_add(wait_timeout_ns)));
            }
        } else {
            let _ = multi.set_input_state(t_idx, ParticipationState::Idle);
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn drain_software_mix_once(
        req_ref: &CaptureRequest,
        manager_stopped: bool,
        mix_quantum: usize,
        multi: &mut MultiInputManager,
        inputs: &mut [MacMixInput],
        in_bytes_scratch: &mut Vec<u8>,
        now_ns: u64,
        cancel: &Cancellation,
    ) {
        if cancel.is_cancelled() {
            return;
        }
        for inp in inputs.iter() {
            inp.stream.arm();
        }

        let working_rate = u64::from(multi.working_format().rate().max(1));
        let max_buf_pkts = 6usize;
        let idle_grace = Duration::from_nanos(
            req_ref
                .mixer_config()
                .idle_grace_ns
                .max(req_ref.mixer_config().alignment_window_ns),
        );

        for (t_idx, target) in req_ref.targets().iter().enumerate() {
            if cancel.is_cancelled() {
                return;
            }
            let snap = multi
                .input_handles()
                .get(t_idx)
                .and_then(InputStatusHandle::snapshot);
            let mut cur_queued = snap.as_ref().map_or(0, |s| s.queued_packets);
            if cur_queued >= max_buf_pkts {
                continue;
            }
            let Some(inp) = inputs
                .iter_mut()
                .find(|inp| inp.target_idx == t_idx && !inp.eof)
            else {
                if cur_queued == 0 {
                    let end_reason = inputs
                        .iter()
                        .find(|inp| inp.target_idx == t_idx)
                        .and_then(|inp| inp.stream.end_reason());
                    Self::finish_eof_slot(
                        target,
                        manager_stopped,
                        end_reason,
                        t_idx,
                        now_ns,
                        multi,
                    );
                }
                continue;
            };
            let bpf = inp.stream.format().bytes_per_frame();
            let stream_rate = u64::from(inp.stream.format().rate().max(1));
            let is_resampled = stream_rate != working_rate;
            let base_quantum = (stream_rate * mix_quantum as u64).div_ceil(working_rate) as usize;
            let is_cold = snap
                .as_ref()
                .is_some_and(|s| s.participation_state == ParticipationState::Starting);

            while cur_queued < max_buf_pkts && !inp.eof {
                let pull_frames = if is_resampled && is_cold && cur_queued == 0 {
                    base_quantum
                        .saturating_add(32)
                        .clamp(1, MAX_FRAMES_PER_SLOT)
                } else {
                    base_quantum.clamp(1, MAX_FRAMES_PER_SLOT)
                };
                let dst_bytes = pull_frames * bpf;
                if in_bytes_scratch.len() < dst_bytes {
                    in_bytes_scratch.resize(dst_bytes, 0);
                }
                match inp.stream.read_into_with_cancel(
                    &mut in_bytes_scratch[..dst_bytes],
                    pull_frames,
                    Duration::ZERO,
                    cancel.clone(),
                ) {
                    Ok(res) if res.frames > 0 => {
                        inp.last_active = Some(Instant::now());
                        let stamp = res.first_packet.and_then(|a| a.header.timestamp);
                        let _ = multi.push_raw_input_bytes(
                            t_idx,
                            &in_bytes_scratch[..res.frames * bpf],
                            stamp,
                            now_ns,
                        );
                        if res.reason == PartialReason::Eof {
                            inp.eof = true;
                        }
                        cur_queued = multi
                            .input_handles()
                            .get(t_idx)
                            .and_then(InputStatusHandle::snapshot)
                            .map_or(0, |s| s.queued_packets);
                    }
                    Ok(res) if res.reason == PartialReason::Boundary => continue,
                    Ok(res) => {
                        if res.reason == PartialReason::Eof {
                            inp.eof = true;
                        }
                        break;
                    }
                    Err(_) => break,
                }
            }

            if cur_queued == 0 {
                if inp.eof {
                    Self::finish_eof_slot(
                        target,
                        manager_stopped,
                        inp.stream.end_reason(),
                        t_idx,
                        now_ns,
                        multi,
                    );
                } else if inp.last_active.is_some_and(|t| t.elapsed() >= idle_grace) {
                    let _ = multi.set_input_state(t_idx, ParticipationState::Idle);
                }
            }
        }
    }
}

impl CaptureManagerBackend for PlatformManager {
    fn open_with_options(
        request: CaptureRequest,
        overflow: Overflow,
        timing: TimingRequirement,
    ) -> Result<Self, CapabilityError> {
        Self::open_impl(request, overflow, timing, false, None, None)
    }

    #[inline]
    fn plan(&self) -> &CapturePlanReport {
        &self.plan
    }

    fn selected_backend(&self) -> BackendId {
        self.plan.selected_backend.unwrap_or_else(|| {
            self.plan
                .target_plans
                .first()
                .map_or(BackendId::CoreAudio, |p| p.resolved_backend)
        })
    }

    #[inline]
    fn is_software_mix(&self) -> bool {
        matches!(self.engine, PlatformExecutionEngine::SoftwareMix { .. })
    }

    fn working_format(&self) -> Option<&Arc<Format>> {
        match &self.engine {
            PlatformExecutionEngine::PassThrough { stream, .. } => {
                stream.as_ref().map(AudioStreamBackend::format)
            }
            PlatformExecutionEngine::SoftwareMix { multi, .. } => Some(multi.working_format()),
        }
    }

    fn output_format(&self) -> Option<&Arc<Format>> {
        match &self.engine {
            PlatformExecutionEngine::PassThrough {
                stream, post_stage, ..
            } => post_stage
                .as_ref()
                .map(|ps| ps.output_format())
                .or_else(|| stream.as_ref().map(AudioStreamBackend::format)),
            PlatformExecutionEngine::SoftwareMix { multi, .. } => Some(multi.output_format()),
        }
    }

    #[inline]
    fn targets(&self) -> &[CaptureTarget] {
        self.request.targets()
    }

    fn input_handles(&self) -> &[InputStatusHandle] {
        match &self.engine {
            PlatformExecutionEngine::SoftwareMix { multi, .. } => multi.input_handles(),
            PlatformExecutionEngine::PassThrough { .. } => &[],
        }
    }

    fn membership_descriptor(&self) -> Option<MembershipDescriptor> {
        match &self.engine {
            PlatformExecutionEngine::SoftwareMix { multi, .. } => {
                Some(multi.membership_descriptor())
            }
            PlatformExecutionEngine::PassThrough { .. } => None,
        }
    }

    #[inline]
    fn last_block_metadata(&self) -> Option<MixedBlockMetadata> {
        self.last_metadata
    }

    #[inline]
    fn session_id(&self) -> u64 {
        self.session_counter
    }

    #[inline]
    fn segment_id(&self) -> u64 {
        self.segment_counter
    }

    #[inline]
    fn on_format_change(&self) -> OnFormatChange {
        self.request.on_format_change()
    }

    #[inline]
    fn route_guard(&self) -> Option<&RouteRollbackGuard> {
        Some(&self.route_guard)
    }

    fn update_targets(&mut self, new_targets: Vec<CaptureTarget>) -> Result<u64, CapabilityError> {
        self.update_targets_impl(new_targets)
    }

    fn notify_default_device_changed(
        &mut self,
        new_device_id: Option<&str>,
    ) -> Result<bool, CapabilityError> {
        self.notify_default_flow_changed(TargetKind::DefaultOutput, new_device_id)
    }

    fn notify_default_input_changed(
        &mut self,
        new_device_id: Option<&str>,
    ) -> Result<bool, CapabilityError> {
        self.notify_default_flow_changed(TargetKind::DefaultInput, new_device_id)
    }

    fn reopen_relaunched_target(
        &mut self,
        target_index: usize,
        new_pid: u32,
    ) -> Result<(), CapabilityError> {
        self.reopen_relaunched_target_impl(target_index, new_pid)
    }

    #[inline]
    fn default_cancel(&self) -> Cancellation {
        self.default_cancel.clone()
    }

    fn read_with_cancel(
        &mut self,
        frames: usize,
        timeout: Duration,
        cancel: Cancellation,
    ) -> Result<ReadResult, ReadError> {
        if frames == 0 {
            return Err(ReadError::InvalidRequest);
        }
        self.poll_default_device_follow();
        let _guard = self.read_lock.try_lock().map_err(|err| match err {
            TryLockError::WouldBlock => ReadError::AlreadyPending,
            TryLockError::Poisoned(_) => ReadError::Poisoned,
        })?;

        if let Some(boundary) = self.pending_boundary.take() {
            return Ok(ReadResult {
                frames: 0,
                chunks: Vec::new(),
                first_packet: None,
                last_packet: None,
                reason: PartialReason::Boundary,
                control: Some(ordering::Control {
                    sequence: 0,
                    generation: boundary.session,
                    segment: boundary.segment,
                    format: boundary.format,
                    kind: ordering::ControlKind::Recovered,
                    losses: ordering::Losses::default(),
                    records: 1,
                }),
                copies: Default::default(),
            });
        }
        if self.aborted {
            return Ok(ReadResult {
                frames: 0,
                chunks: Vec::new(),
                first_packet: None,
                last_packet: None,
                reason: PartialReason::Eof,
                control: None,
                copies: Default::default(),
            });
        }
        if self.terminal_error.is_some() {
            return Ok(ReadResult {
                frames: 0,
                chunks: Vec::new(),
                first_packet: None,
                last_packet: None,
                reason: PartialReason::Failure(Failure::Backend),
                control: None,
                copies: Default::default(),
            });
        }
        if cancel.is_cancelled() {
            return Ok(ReadResult {
                frames: 0,
                chunks: Vec::new(),
                first_packet: None,
                last_packet: None,
                reason: PartialReason::Cancelled,
                control: None,
                copies: Default::default(),
            });
        }
        drop(_guard);

        let req_ref = &self.request;
        let manager_stopped = self.stopped;
        match &mut self.engine {
            PlatformExecutionEngine::PassThrough {
                stream, post_stage, ..
            } => {
                if let Some(st) = post_stage.as_mut() {
                    let (res, meta) = st.read_owned(
                        stream.as_mut(),
                        frames,
                        CallerWait::from_timeout(timeout),
                        &cancel,
                        self.segment_counter,
                        None,
                    )?;
                    self.last_metadata = Some(meta);
                    Ok(res)
                } else {
                    let Some(active) = stream.as_mut() else {
                        return Ok(ReadResult {
                            frames: 0,
                            chunks: Vec::new(),
                            first_packet: None,
                            last_packet: None,
                            reason: PartialReason::Eof,
                            control: None,
                            copies: Default::default(),
                        });
                    };
                    let res = active.read_with_cancel(frames, timeout, cancel)?;
                    if res.frames > 0 {
                        self.last_metadata = Some(MixedBlockMetadata {
                            membership_version: self.segment_counter,
                            contributing_mask: 1,
                            late_inputs: 0,
                            failed_inputs: 0,
                            nonfinite_inputs: 0,
                            synthesized_silence: false,
                            clipped_samples: 0,
                            nonfinite_samples: 0,
                            drift_slips: 0,
                            skew_estimate_ns: Some(0),
                            skew_uncertainty_ns: Some(0),
                        });
                    }
                    Ok(res)
                }
            }
            PlatformExecutionEngine::SoftwareMix {
                block_frames,
                multi,
                inputs,
                in_bytes_scratch,
                ..
            } => {
                let mix_quantum = *block_frames;
                let (res, meta) = multi.schedule_mixed_owned(
                    frames,
                    CallerWait::from_timeout(timeout),
                    &cancel,
                    |multi_inner, now_ns| {
                        Self::drain_software_mix_once(
                            req_ref,
                            manager_stopped,
                            mix_quantum,
                            multi_inner,
                            inputs,
                            in_bytes_scratch,
                            now_ns,
                            &cancel,
                        );
                    },
                )?;
                self.last_metadata = Some(meta);
                Ok(res)
            }
        }
    }

    fn read_into_with_cancel(
        &mut self,
        destination: &mut [u8],
        frames: usize,
        timeout: Duration,
        cancel: Cancellation,
    ) -> Result<ReadResult, ReadError> {
        if frames == 0 {
            return Err(ReadError::InvalidRequest);
        }
        self.poll_default_device_follow();
        let _guard = self.read_lock.try_lock().map_err(|err| match err {
            TryLockError::WouldBlock => ReadError::AlreadyPending,
            TryLockError::Poisoned(_) => ReadError::Poisoned,
        })?;

        if let Some(boundary) = self.pending_boundary.take() {
            return Ok(ReadResult {
                frames: 0,
                chunks: Vec::new(),
                first_packet: None,
                last_packet: None,
                reason: PartialReason::Boundary,
                control: Some(ordering::Control {
                    sequence: 0,
                    generation: boundary.session,
                    segment: boundary.segment,
                    format: boundary.format,
                    kind: ordering::ControlKind::Recovered,
                    losses: ordering::Losses::default(),
                    records: 1,
                }),
                copies: Default::default(),
            });
        }
        if self.aborted {
            return Ok(ReadResult {
                frames: 0,
                chunks: Vec::new(),
                first_packet: None,
                last_packet: None,
                reason: PartialReason::Eof,
                control: None,
                copies: Default::default(),
            });
        }
        if self.terminal_error.is_some() {
            return Ok(ReadResult {
                frames: 0,
                chunks: Vec::new(),
                first_packet: None,
                last_packet: None,
                reason: PartialReason::Failure(Failure::Backend),
                control: None,
                copies: Default::default(),
            });
        }
        if cancel.is_cancelled() {
            return Ok(ReadResult {
                frames: 0,
                chunks: Vec::new(),
                first_packet: None,
                last_packet: None,
                reason: PartialReason::Cancelled,
                control: None,
                copies: Default::default(),
            });
        }
        drop(_guard);

        let req_ref = &self.request;
        let manager_stopped = self.stopped;
        match &mut self.engine {
            PlatformExecutionEngine::PassThrough {
                stream, post_stage, ..
            } => {
                if let Some(st) = post_stage.as_mut() {
                    let (res, meta) = st.read_into(
                        stream.as_mut(),
                        destination,
                        frames,
                        CallerWait::from_timeout(timeout),
                        &cancel,
                        self.segment_counter,
                        None,
                    )?;
                    self.last_metadata = Some(meta);
                    Ok(res)
                } else {
                    let Some(active) = stream.as_mut() else {
                        return Ok(ReadResult {
                            frames: 0,
                            chunks: Vec::new(),
                            first_packet: None,
                            last_packet: None,
                            reason: PartialReason::Eof,
                            control: None,
                            copies: Default::default(),
                        });
                    };
                    let res = active.read_into_with_cancel(destination, frames, timeout, cancel)?;
                    if res.frames > 0 {
                        self.last_metadata = Some(MixedBlockMetadata {
                            membership_version: self.segment_counter,
                            contributing_mask: 1,
                            late_inputs: 0,
                            failed_inputs: 0,
                            nonfinite_inputs: 0,
                            synthesized_silence: false,
                            clipped_samples: 0,
                            nonfinite_samples: 0,
                            drift_slips: 0,
                            skew_estimate_ns: Some(0),
                            skew_uncertainty_ns: Some(0),
                        });
                    }
                    Ok(res)
                }
            }
            PlatformExecutionEngine::SoftwareMix {
                block_frames,
                multi,
                inputs,
                in_bytes_scratch,
                ..
            } => {
                let mix_quantum = *block_frames;
                let (res, meta) = multi.schedule_mixed_into(
                    destination,
                    frames,
                    CallerWait::from_timeout(timeout),
                    &cancel,
                    |multi_inner, now_ns| {
                        Self::drain_software_mix_once(
                            req_ref,
                            manager_stopped,
                            mix_quantum,
                            multi_inner,
                            inputs,
                            in_bytes_scratch,
                            now_ns,
                            &cancel,
                        );
                    },
                )?;
                self.last_metadata = Some(meta);
                Ok(res)
            }
        }
    }

    fn stop(&mut self, mode: Stop) {
        self.stopped = true;
        self.default_observer = None;
        self.default_input_observer = None;
        if mode == Stop::Abort {
            self.aborted = true;
            self.pending_boundary = None;
        }
        match &mut self.engine {
            PlatformExecutionEngine::PassThrough {
                stream,
                post_stage,
                topology,
            } => {
                if let Some(st) = post_stage.as_mut() {
                    if mode == Stop::Abort {
                        st.clear_pending_output();
                        st.detach_stream();
                    }
                    let _ = st.session_notifier().notify();
                }
                if let Some(active) = stream.as_ref() {
                    active.stop(mode);
                }
                if let Some(topo) = topology {
                    topo.shutdown();
                }
            }
            PlatformExecutionEngine::SoftwareMix {
                multi,
                inputs,
                sub_topologies,
                ..
            } => {
                if mode == Stop::Abort {
                    multi.clear_pending_output();
                }
                let _ = multi.session_notifier().notify();
                for inp in inputs {
                    if mode == Stop::Abort {
                        inp.subscription = None;
                    }
                    inp.stream.stop(mode);
                }
                for (_, topo) in sub_topologies {
                    topo.shutdown();
                }
            }
        }
    }

    fn wait_cleanup(&mut self, timeout: Duration) -> bool {
        let started = Instant::now();
        match &mut self.engine {
            PlatformExecutionEngine::PassThrough {
                stream, topology, ..
            } => {
                if let Some(topo) = topology {
                    topo.shutdown();
                }
                if let Some(active) = stream.as_ref() {
                    let rem = timeout.saturating_sub(started.elapsed());
                    let _ = active.wait_cleanup(rem);
                }
            }
            PlatformExecutionEngine::SoftwareMix {
                inputs,
                sub_topologies,
                ..
            } => {
                for (_, topo) in sub_topologies {
                    topo.shutdown();
                }
                for inp in inputs {
                    let rem = timeout.saturating_sub(started.elapsed());
                    let _ = inp.stream.wait_cleanup(rem);
                }
            }
        }
        self.resources_done()
    }

    fn resources_done(&self) -> bool {
        match &self.engine {
            PlatformExecutionEngine::PassThrough {
                stream, topology, ..
            } => {
                stream
                    .as_ref()
                    .is_none_or(AudioStreamBackend::resources_done)
                    && topology
                        .as_ref()
                        .is_none_or(PlatformTopologyController::is_finished)
            }
            PlatformExecutionEngine::SoftwareMix {
                inputs,
                sub_topologies,
                ..
            } => {
                inputs
                    .iter()
                    .all(|inp| AudioStreamBackend::resources_done(&inp.stream))
                    && sub_topologies.iter().all(|(_, topo)| topo.is_finished())
            }
        }
    }
}

impl Drop for PlatformManager {
    fn drop(&mut self) {
        self.stop(Stop::Abort);
        let _ = self.wait_cleanup(self.cleanup_timeout.min(Duration::from_millis(500)));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        CaptureManager,
        core::schema::{
            CombineMode, InputConversionPolicy, OnRootExit, ProcessIdentity, ProcessScope,
        },
        coreaudio_stream::CoreAudioTapStream,
    };

    fn make_tone_packets_i16_mono(
        rate_hz: u32,
        freq: f64,
        packets: usize,
        frames_per_pkt: usize,
    ) -> Vec<(Vec<u8>, usize, u64)> {
        let mut out = Vec::with_capacity(packets);
        let step_ns = ((frames_per_pkt as u64) * 1_000_000_000) / u64::from(rate_hz);
        for p in 0..packets {
            let mut bytes = Vec::with_capacity(frames_per_pkt * 2);
            for n in 0..frames_per_pkt {
                let idx = p * frames_per_pkt + n;
                let t = idx as f64 / f64::from(rate_hz);
                let s =
                    (0.25 * (2.0 * std::f64::consts::PI * freq * t).sin() * 32767.0).round() as i16;
                bytes.extend_from_slice(&s.to_le_bytes());
            }
            out.push((bytes, frames_per_pkt, 10_000_000 + (p as u64) * step_ns));
        }
        out
    }

    fn make_tone_packets_f32_stereo(
        rate_hz: u32,
        freq_l: f64,
        freq_r: f64,
        packets: usize,
        frames_per_pkt: usize,
    ) -> Vec<(Vec<u8>, usize, u64)> {
        let mut out = Vec::with_capacity(packets);
        let step_ns = ((frames_per_pkt as u64) * 1_000_000_000) / u64::from(rate_hz);
        for p in 0..packets {
            let mut bytes = Vec::with_capacity(frames_per_pkt * 8);
            for n in 0..frames_per_pkt {
                let idx = p * frames_per_pkt + n;
                let t = idx as f64 / f64::from(rate_hz);
                let l = (0.25 * (2.0 * std::f64::consts::PI * freq_l * t).sin()) as f32;
                let r = (0.25 * (2.0 * std::f64::consts::PI * freq_r * t).sin()) as f32;
                bytes.extend_from_slice(&l.to_le_bytes());
                bytes.extend_from_slice(&r.to_le_bytes());
            }
            out.push((bytes, frames_per_pkt, 10_000_000 + (p as u64) * step_ns));
        }
        out
    }

    fn read_into_via_generic_manager<B: CaptureManagerBackend>(
        mgr: &mut crate::core::traits::CaptureManager<B>,
        dst: &mut [u8],
        frames: usize,
        timeout: Duration,
    ) -> Result<ReadResult, ReadError> {
        mgr.read_into(dst, frames, timeout)
    }

    #[test]
    fn platform_manager_shared_out_pool_zero_steady_allocations_and_format_gates()
    -> Result<(), CapabilityError> {
        let fmt_16k = Arc::new(
            Format::new(
                SampleType::I16,
                ByteOrder::Little,
                16_000,
                1,
                Layout::Known(Arc::from([Channel::Mono])),
            )
            .unwrap(),
        );
        let fmt_48k = Arc::new(
            Format::new(
                SampleType::F32,
                ByteOrder::Little,
                48_000,
                2,
                Layout::Known(Arc::from([Channel::FrontLeft, Channel::FrontRight])),
            )
            .unwrap(),
        );

        let budget = StorageBudget::new(8, 32 * 1024 * 1024).unwrap();
        let app_t = CaptureTarget::application(
            ProcessIdentity {
                pid: 4200,
                generation: 999_000,
            },
            Some("dev.cspa.app".into()),
            Some("CSPAApp".into()),
            None,
            ProcessScope::Exact,
            OnRootExit::Stop,
        )
        .unwrap()
        .with_backend(BackendId::ScreenCaptureKit);
        let mic_t = CaptureTarget::input_device("ca-mic-0")
            .unwrap()
            .with_backend(BackendId::CoreAudio);

        let s_app = PlatformStream::CoreAudio(CoreAudioTapStream::from_synthetic_packets(
            fmt_48k.clone(),
            2,
            make_tone_packets_f32_stereo(48_000, 1000.0, 1500.0, 50, 480),
            &budget,
        )?);
        let s_mic = PlatformStream::CoreAudio(CoreAudioTapStream::from_synthetic_packets(
            fmt_16k.clone(),
            5,
            make_tone_packets_i16_mono(16_000, 500.0, 50, 160),
            &budget,
        )?);
        let stream_only_bytes = budget.reserved_bytes();
        assert_eq!(budget.resident_sessions(), 2);

        let mut mgr = CaptureManager::from_backend(PlatformManager::from_synthetic_streams(
            CaptureRequest::new(vec![app_t, mic_t]),
            vec![
                (BackendId::ScreenCaptureKit, s_app),
                (BackendId::CoreAudio, s_mic),
            ],
            budget.clone(),
        )?);
        assert_eq!(budget.resident_sessions(), 2);
        assert!(budget.reserved_bytes() > stream_only_bytes);
        assert!(mgr.is_software_mix());
        assert_eq!(mgr.working_format().unwrap().rate(), 48_000);
        assert!(mgr.route_guard().is_some_and(|g| !g.allow_reroute()));

        let mut dst = [0u8; 256 * 8];
        for _ in 0..2 {
            let _ =
                read_into_via_generic_manager(&mut mgr, &mut dst, 256, Duration::from_millis(40))
                    .unwrap();
        }
        let mut measured_reads = 0usize;
        let allocs = allocation_counter::measure(|| {
            for _ in 0..64 {
                let res = read_into_via_generic_manager(
                    &mut mgr,
                    &mut dst,
                    256,
                    Duration::from_millis(40),
                )
                .unwrap();
                if res.frames > 0 {
                    measured_reads += 1;
                }
            }
        });
        assert!(measured_reads >= 40);
        assert_eq!(
            allocs.count_total, 0,
            "CaptureManager<PlatformManager>::read_into allocated {} times in steady state",
            allocs.count_total
        );
        assert!(
            mgr.last_block_metadata()
                .unwrap()
                .skew_estimate_ns
                .is_none()
        );
        mgr.stop(Stop::Abort);
        assert!(mgr.wait_cleanup(Duration::from_secs(2)));

        let follow_in = CaptureTarget::microphone(DefaultDeviceMode::Follow);
        let pt_s1 = PlatformStream::CoreAudio(CoreAudioTapStream::from_synthetic_packets(
            fmt_16k.clone(),
            3,
            make_tone_packets_i16_mono(16_000, 440.0, 2, 160),
            &budget,
        )?);
        let pt_s2 = PlatformStream::CoreAudio(CoreAudioTapStream::from_synthetic_packets(
            fmt_48k.clone(),
            4,
            make_tone_packets_f32_stereo(48_000, 440.0, 440.0, 2, 480),
            &budget,
        )?);
        let mut pt_fail = PlatformManager::from_synthetic_streams(
            CaptureRequest::single(follow_in.clone()).with_on_format_change(OnFormatChange::Fail),
            vec![(BackendId::CoreAudio, pt_s1)],
            budget.clone(),
        )?;
        assert_eq!(
            pt_fail.apply_opened_default_stream_for_test(TargetKind::DefaultInput, pt_s2),
            Err(CapabilityError::FormatChangeRejected)
        );
        drop(pt_fail);

        let mix_s1 = PlatformStream::CoreAudio(CoreAudioTapStream::from_synthetic_packets(
            fmt_16k.clone(),
            3,
            make_tone_packets_i16_mono(16_000, 440.0, 2, 160),
            &budget,
        )?);
        let mix_s2 = PlatformStream::CoreAudio(CoreAudioTapStream::from_synthetic_packets(
            fmt_48k.clone(),
            4,
            make_tone_packets_f32_stereo(48_000, 440.0, 440.0, 2, 480),
            &budget,
        )?);
        let mut mix_fail = PlatformManager::from_synthetic_streams(
            CaptureRequest::single(follow_in.clone())
                .with_combine_mode(CombineMode::CspaMixer)
                .with_on_format_change(OnFormatChange::Fail),
            vec![(BackendId::CoreAudio, mix_s1)],
            budget.clone(),
        )?;
        assert_eq!(
            mix_fail.apply_opened_default_stream_for_test(TargetKind::DefaultInput, mix_s2),
            Err(CapabilityError::FormatChangeRejected)
        );
        drop(mix_fail);

        let adapt_s1 = PlatformStream::CoreAudio(CoreAudioTapStream::from_synthetic_packets(
            fmt_16k.clone(),
            3,
            make_tone_packets_i16_mono(16_000, 440.0, 4, 160),
            &budget,
        )?);
        let adapt_s2 = PlatformStream::CoreAudio(CoreAudioTapStream::from_synthetic_packets(
            fmt_48k.clone(),
            4,
            make_tone_packets_f32_stereo(48_000, 440.0, 440.0, 4, 480),
            &budget,
        )?);
        let mut mix_adapt = PlatformManager::from_synthetic_streams(
            CaptureRequest::single(follow_in).with_combine_mode(CombineMode::CspaMixer),
            vec![(BackendId::CoreAudio, adapt_s1)],
            budget.clone(),
        )?;
        assert_eq!(mix_adapt.working_format().unwrap().rate(), 16_000);
        assert_eq!(
            mix_adapt.apply_opened_default_stream_for_test(TargetKind::DefaultInput, adapt_s2),
            Ok(true)
        );
        assert_eq!(mix_adapt.working_format().unwrap().rate(), 48_000);
        drop(mix_adapt);

        let sa = PlatformStream::CoreAudio(CoreAudioTapStream::from_synthetic_packets(
            fmt_48k,
            1,
            make_tone_packets_f32_stereo(48_000, 440.0, 440.0, 2, 480),
            &budget,
        )?);
        let sb = PlatformStream::CoreAudio(CoreAudioTapStream::from_synthetic_packets(
            fmt_16k,
            2,
            make_tone_packets_i16_mono(16_000, 440.0, 2, 160),
            &budget,
        )?);
        let strict_err = PlatformManager::from_synthetic_streams(
            CaptureRequest::new(vec![
                CaptureTarget::device("ca-out-0").unwrap(),
                CaptureTarget::input_device("ca-in-0").unwrap(),
            ])
            .with_input_conversion(InputConversionPolicy::StrictNoResample),
            vec![(BackendId::CoreAudio, sa), (BackendId::CoreAudio, sb)],
            budget,
        )
        .err();
        assert_eq!(strict_err, Some(CapabilityError::UnsupportedFormat));

        let pt_budget = StorageBudget::new(8, 32 * 1024 * 1024).unwrap();
        let fmt_pt = Arc::new(
            Format::new(
                SampleType::F32,
                ByteOrder::Little,
                48_000,
                2,
                Layout::Known(Arc::from([Channel::FrontLeft, Channel::FrontRight])),
            )
            .unwrap(),
        );
        let pt_t = CaptureTarget::device("ca-pt-conv")
            .unwrap()
            .with_backend(BackendId::CoreAudio)
            .with_gain(0.5)
            .unwrap();
        let pt_stream = PlatformStream::CoreAudio(CoreAudioTapStream::from_synthetic_packets(
            fmt_pt.clone(),
            1,
            make_tone_packets_f32_stereo(48_000, 1000.0, 1000.0, 60, 480),
            &pt_budget,
        )?);
        let i16_16k = Format::new(
            SampleType::I16,
            ByteOrder::Little,
            16_000,
            1,
            Layout::Known(Arc::from([Channel::Mono])),
        )
        .unwrap();
        let conv_cfg = crate::core::schema::OutputConverterConfig::new(
            i16_16k,
            crate::core::schema::DitherMode::None,
        );
        let mut conv_mgr = CaptureManager::from_backend(PlatformManager::from_synthetic_streams(
            CaptureRequest::single(pt_t).with_output_converter(Some(conv_cfg)),
            vec![(BackendId::CoreAudio, pt_stream)],
            pt_budget,
        )?);
        assert!(!conv_mgr.is_software_mix());
        assert_eq!(conv_mgr.output_format().unwrap().rate(), 16_000);
        assert_eq!(conv_mgr.output_format().unwrap().channels(), 1);
        assert_eq!(conv_mgr.output_format().unwrap().sample(), SampleType::I16);
        let mut i16_dst = [0u8; 160 * 2];
        let first_pt = conv_mgr
            .read_into(&mut i16_dst, 160, Duration::from_millis(40))
            .unwrap();
        assert!(first_pt.frames == 150 || first_pt.frames == 160);
        let second_pt = conv_mgr
            .read_into(&mut i16_dst, 160, Duration::from_millis(40))
            .unwrap();
        assert_eq!(second_pt.frames, 160);
        for _ in 0..2 {
            let r = conv_mgr
                .read_into(&mut i16_dst, 160, Duration::from_millis(40))
                .unwrap();
            assert_eq!(r.frames, 160);
        }
        let pt_allocs = allocation_counter::measure(|| {
            for _ in 0..32 {
                let r = conv_mgr
                    .read_into(&mut i16_dst, 160, Duration::from_millis(40))
                    .unwrap();
                assert_eq!(r.frames, 160);
            }
        });
        assert_eq!(
            pt_allocs.count_total, 0,
            "pt_allocs: count_total={}, bytes_total={}",
            pt_allocs.count_total, pt_allocs.bytes_total
        );
        drop(conv_mgr);

        // Live silent peer (`!close_on_exhaust`) + active peer delivers first block in `< 15 ms`
        // (`0` `20 ms` silent-peer stall) and cleans up in `< 25 ms`.
        let quiet_budget = StorageBudget::new(8, 16 * 1024 * 1024).unwrap();
        let silent_t = CaptureTarget::input_device("ca-quiet-mic")
            .unwrap()
            .with_backend(BackendId::CoreAudio);
        let active_t = CaptureTarget::device("ca-active-sys")
            .unwrap()
            .with_backend(BackendId::CoreAudio);
        let silent_s = PlatformStream::CoreAudio(CoreAudioTapStream::from_synthetic_packets_ext(
            fmt_pt.clone(),
            3,
            Vec::new(),
            false,
            &quiet_budget,
        )?);
        let active_s = PlatformStream::CoreAudio(CoreAudioTapStream::from_synthetic_packets_ext(
            fmt_pt,
            1,
            make_tone_packets_f32_stereo(48_000, 1000.0, 1000.0, 8, 480),
            false,
            &quiet_budget,
        )?);
        let mut quiet_mgr = CaptureManager::from_backend(PlatformManager::from_synthetic_streams(
            CaptureRequest::new(vec![silent_t, active_t]),
            vec![
                (BackendId::CoreAudio, silent_s),
                (BackendId::CoreAudio, active_s),
            ],
            quiet_budget,
        )?);
        let mut q_dst = [0u8; 256 * 8];
        let t_first = Instant::now();
        let q_res = quiet_mgr
            .read_into(&mut q_dst, 256, Duration::from_millis(200))
            .unwrap();
        let first_lat = t_first.elapsed();
        assert_eq!(q_res.frames, 256);
        assert!(
            first_lat < Duration::from_millis(15),
            "expected < 15ms first block without 20ms silent-peer stall, got {first_lat:?}"
        );
        let t_stop = Instant::now();
        quiet_mgr.stop(Stop::Abort);
        assert!(quiet_mgr.wait_cleanup(Duration::from_millis(500)));
        assert!(
            t_stop.elapsed() < Duration::from_millis(25),
            "expected < 25ms event-driven wait_cleanup, got {:?}",
            t_stop.elapsed()
        );

        Ok(())
    }
}
