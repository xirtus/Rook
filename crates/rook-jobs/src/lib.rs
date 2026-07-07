use anyhow::{anyhow, Context, Result};
use crossbeam_channel::{unbounded, Receiver, Sender};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashSet, VecDeque};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::Arc,
    thread,
    time::Duration,
};
use thiserror::Error;
use uuid::Uuid;

use rook_core::asset::FileFingerprint;
use rook_media_io::{
    detect_scenes, detect_silence, extract_audio_wav16k, extract_frame_rgb,
    extract_frame_rgb_letterbox, generate_proxy, generate_thumbnail, generate_waveform,
    measure_loudness, measure_motion, probe_media,
};
use rook_project_db::{app_data_dir, AssetRow, JobRow, ProjectDb};
use rook_semantic::{
    build_semantic_plan_package, AnalysisKind, AnalysisPass, AnalysisPassId, EmbeddingRef,
    EventGraph, FrameRange, Modality, PlanningTraceEvent, PlanningTraceStage, PrerenderJobKind,
    PrerenderRequest, SemanticKind, SemanticObject, SemanticPlanBuildConfig, SemanticPlanPackage,
    SemanticSidecar,
};

#[derive(Debug, Error)]
pub enum JobError {
    #[error("worker stopped")]
    Stopped,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
pub enum JobKind {
    Waveform,
    Thumbnails,
    Proxy,
    SeekIndex,
    Analysis(AnalysisKind),
    Prerender(PrerenderJobKind),
}

impl JobKind {
    pub fn db_kind(self) -> &'static str {
        match self {
            JobKind::Waveform => "waveform",
            JobKind::Thumbnails => "thumbs",
            JobKind::Proxy => "proxy",
            JobKind::SeekIndex => "seek_index",
            JobKind::Analysis(kind) => analysis_kind_db_name(kind),
            JobKind::Prerender(kind) => prerender_kind_db_name(kind),
        }
    }

    pub fn analysis_kind(self) -> Option<AnalysisKind> {
        match self {
            JobKind::Analysis(kind) => Some(kind),
            _ => None,
        }
    }

    pub fn is_analysis(self) -> bool {
        self.analysis_kind().is_some()
    }

    pub fn prerender_kind(self) -> Option<PrerenderJobKind> {
        match self {
            JobKind::Prerender(kind) => Some(kind),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobSpec {
    pub asset_id: String,
    pub kind: JobKind,
    pub priority: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub enum JobStatus {
    Pending,
    Running,
    Progress(f32),
    Done,
    Failed(String),
    Canceled,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct JobEvent {
    pub id: String,
    pub asset_id: String,
    pub kind: JobKind,
    pub status: JobStatus,
}

#[derive(Clone)]
pub struct JobsHandle {
    tx_submit: Sender<(String, JobSpec)>,
    tx_cancel: Sender<String>,
    pub rx_events: Receiver<JobEvent>,
    db_path: Arc<PathBuf>,
}

/// Queue facade for heavyweight semantic analysis jobs.
///
/// It only schedules and persists jobs. Model adapters are intentionally not
/// part of this slice; workers serialize analysis execution through one shared
/// lane so later STT/detection/embedding runners never load concurrently.
#[derive(Clone)]
pub struct AnalysisQueueManager {
    jobs: JobsHandle,
    memory_budget_gb: u32,
}

#[derive(Clone)]
pub struct PrerenderQueueManager {
    jobs: JobsHandle,
}

#[derive(Clone)]
pub struct SemanticJobFeedbackManager {
    db_path: Arc<PathBuf>,
    project_id: String,
}

pub const DEFAULT_ANALYSIS_MEMORY_BUDGET_GB: u32 = 16;

pub const DEFAULT_ANALYSIS_ORDER: &[AnalysisKind] = &[
    AnalysisKind::SceneDetection,
    AnalysisKind::SpeechToText,
    AnalysisKind::ObjectDetection,
    AnalysisKind::FaceClustering,
    AnalysisKind::ActionRecognition,
    AnalysisKind::EmotionAnalysis,
    AnalysisKind::AudioEvents,
    AnalysisKind::Embeddings,
];

pub struct JobsRuntime {
    _queue: Arc<Mutex<VecDeque<(String, JobSpec)>>>,
    rx_submit: Receiver<(String, JobSpec)>,
    rx_cancel: Receiver<String>,
    tx_events: Sender<JobEvent>,
    _workers: Vec<thread::JoinHandle<()>>,
    canceled: Arc<Mutex<HashSet<String>>>,
    _db_path: Arc<PathBuf>,
}

impl JobsRuntime {
    pub fn start(db_path: PathBuf, num_workers: usize) -> JobsHandle {
        let (tx_submit, rx_submit) = unbounded::<(String, JobSpec)>();
        let (tx_cancel, rx_cancel) = unbounded::<String>();
        let (tx_events, rx_events) = unbounded::<JobEvent>();
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let canceled = Arc::new(Mutex::new(HashSet::new()));
        let analysis_lane = Arc::new(Mutex::new(()));

        let db_path_arc = Arc::new(db_path);
        // Preload pending jobs from DB
        {
            if let Ok(db) = ProjectDb::open_or_create(db_path_arc.as_ref()) {
                let _ = db.reset_running_jobs();
                if let Ok(rows) = db.list_pending_jobs() {
                    let mut q = queue.lock();
                    for row in rows {
                        if let Some(spec) = job_spec_from_row(&row) {
                            push_job_locked(&mut q, row.id.clone(), spec);
                        }
                    }
                }
            }
        }

        let runtime = JobsRuntime {
            _queue: queue.clone(),
            rx_submit,
            rx_cancel,
            tx_events: tx_events.clone(),
            _workers: Vec::new(),
            canceled: canceled.clone(),
            _db_path: db_path_arc.clone(),
        };
        runtime.spawn_workers(
            num_workers,
            queue.clone(),
            db_path_arc.clone(),
            analysis_lane.clone(),
        );

        // Feeder thread
        {
            let q = queue.clone();
            let canceled = canceled.clone();
            let rx_s = runtime.rx_submit.clone();
            let rx_c = runtime.rx_cancel.clone();
            let tx_e = runtime.tx_events.clone();
            thread::spawn(move || loop {
                crossbeam_channel::select! {
                    recv(rx_s) -> msg => {
                        if let Ok((id, spec)) = msg {
                            if canceled.lock().contains(&id) { continue; }
                            push_job(&q, id.clone(), spec.clone());
                            let _ = tx_e.send(JobEvent { id, asset_id: spec.asset_id.clone(), kind: spec.kind, status: JobStatus::Pending });
                        }
                        else { break; }
                    }
                    recv(rx_c) -> msg => {
                        if let Ok(id) = msg { canceled.lock().insert(id); }
                        else { break; }
                    }
                    default(Duration::from_millis(10)) => {}
                }
            });
        }

        JobsHandle {
            tx_submit,
            tx_cancel,
            rx_events,
            db_path: db_path_arc,
        }
    }

    fn spawn_workers(
        &self,
        n: usize,
        queue: Arc<Mutex<VecDeque<(String, JobSpec)>>>,
        db_path: Arc<PathBuf>,
        analysis_lane: Arc<Mutex<()>>,
    ) {
        for _ in 0..n {
            let q = queue.clone();
            let tx_e = self.tx_events.clone();
            let canceled = self.canceled.clone();
            let db_path = db_path.clone();
            let analysis_lane = analysis_lane.clone();
            thread::spawn(move || {
                let db = loop {
                    match ProjectDb::open_or_create(db_path.as_ref()) {
                        Ok(db) => break db,
                        Err(e) => {
                            eprintln!("[jobs] failed to open db at {:?}: {e}", db_path);
                            thread::sleep(Duration::from_secs(1));
                        }
                    }
                };
                loop {
                    let job_opt = {
                        let mut ql = q.lock();
                        let mut found: Option<(String, JobSpec)> = None;
                        while let Some((id, spec)) = ql.pop_front() {
                            if !canceled.lock().contains(&id) {
                                found = Some((id, spec));
                                break;
                            }
                        }
                        found
                    };
                    if let Some((id, spec)) = job_opt {
                        if canceled.lock().contains(&id) {
                            let _ = tx_e.send(JobEvent {
                                id,
                                asset_id: spec.asset_id.clone(),
                                kind: spec.kind,
                                status: JobStatus::Canceled,
                            });
                            continue;
                        }
                        let _ = tx_e.send(JobEvent {
                            id: id.clone(),
                            asset_id: spec.asset_id.clone(),
                            kind: spec.kind,
                            status: JobStatus::Running,
                        });
                        let _ = db.update_job_status(&id, "running");

                        let result = if spec.kind.is_analysis() {
                            let _model_lane = analysis_lane.lock();
                            execute_job(&db, &spec)
                        } else {
                            execute_job(&db, &spec)
                        };
                        match result {
                            Ok(_) => {
                                let _ = db.update_job_status(&id, "done");
                                let _ = tx_e.send(JobEvent {
                                    id,
                                    asset_id: spec.asset_id,
                                    kind: spec.kind,
                                    status: JobStatus::Done,
                                });
                            }
                            Err(e) => {
                                let _ = db.update_job_status(&id, "failed");
                                let _ = tx_e.send(JobEvent {
                                    id,
                                    asset_id: spec.asset_id,
                                    kind: spec.kind,
                                    status: JobStatus::Failed(e.to_string()),
                                });
                            }
                        }
                    } else {
                        thread::sleep(Duration::from_millis(10));
                    }
                }
            });
        }
    }
}

impl JobsHandle {
    pub fn enqueue(&self, spec: JobSpec) -> String {
        let id = Uuid::new_v4().to_string();
        let _ = self.tx_submit.send((id.clone(), spec));
        id
    }

    pub fn enqueue_persisted(&self, spec: JobSpec) -> Result<String> {
        let id = Uuid::new_v4().to_string();
        let db = ProjectDb::open_or_create(self.db_path.as_ref())?;
        db.enqueue_job(&id, &spec.asset_id, spec.kind.db_kind(), spec.priority)?;
        let _ = self.tx_submit.send((id.clone(), spec));
        Ok(id)
    }

    pub fn cancel_by_asset(&self, _asset_id: &str) {
        // stub: a real impl would track and cancel
    }

    pub fn cancel_job(&self, job_id: &str) {
        let _ = self.tx_cancel.send(job_id.to_string());
    }

    pub fn with_semantic_feedback(self, project_id: impl Into<String>) -> Self {
        let feedback = SemanticJobFeedbackManager::from_jobs_handle(&self, project_id);
        let forwarded = forward_job_events_with_semantic_feedback(self.rx_events, feedback);
        Self {
            tx_submit: self.tx_submit,
            tx_cancel: self.tx_cancel,
            rx_events: forwarded,
            db_path: self.db_path,
        }
    }
}

impl AnalysisQueueManager {
    pub fn new(jobs: JobsHandle) -> Self {
        Self {
            jobs,
            memory_budget_gb: DEFAULT_ANALYSIS_MEMORY_BUDGET_GB,
        }
    }

    pub fn with_memory_budget_gb(mut self, memory_budget_gb: u32) -> Self {
        self.memory_budget_gb = memory_budget_gb.max(1);
        self
    }

    pub fn memory_budget_gb(&self) -> u32 {
        self.memory_budget_gb
    }

    pub fn enqueue_asset<I>(
        &self,
        asset_id: impl Into<String>,
        kinds: I,
        priority: i32,
    ) -> Result<Vec<String>>
    where
        I: IntoIterator<Item = AnalysisKind>,
    {
        let asset_id = asset_id.into();
        let mut ids = Vec::new();
        for (offset, kind) in kinds.into_iter().enumerate() {
            ids.push(self.jobs.enqueue_persisted(JobSpec {
                asset_id: asset_id.clone(),
                kind: JobKind::Analysis(kind),
                priority: priority - offset as i32,
            })?);
        }
        Ok(ids)
    }

    pub fn enqueue_default_asset(&self, asset_id: impl Into<String>) -> Result<Vec<String>> {
        self.enqueue_asset(asset_id, DEFAULT_ANALYSIS_ORDER.iter().copied(), 0)
    }
}

impl PrerenderQueueManager {
    pub fn new(jobs: JobsHandle) -> Self {
        Self { jobs }
    }

    pub fn enqueue_requests(
        &self,
        requests: &[PrerenderRequest],
        fallback_asset_id: impl Into<String>,
        base_priority: i32,
    ) -> Result<Vec<String>> {
        let fallback_asset_id = fallback_asset_id.into();
        let mut ids = Vec::new();
        for (idx, request) in requests.iter().enumerate() {
            let asset_id = request
                .source_asset_id
                .map(|id| id.0.to_string())
                .unwrap_or_else(|| fallback_asset_id.clone());
            let priority =
                base_priority + (request.priority.clamp(0.0, 1.0) * 1000.0) as i32 - idx as i32;
            ids.push(self.jobs.enqueue_persisted(JobSpec {
                asset_id,
                kind: JobKind::Prerender(request.kind),
                priority,
            })?);
        }
        Ok(ids)
    }
}

impl SemanticJobFeedbackManager {
    pub fn new(db_path: impl Into<PathBuf>, project_id: impl Into<String>) -> Self {
        Self {
            db_path: Arc::new(db_path.into()),
            project_id: project_id.into(),
        }
    }

    pub fn from_jobs_handle(jobs: &JobsHandle, project_id: impl Into<String>) -> Self {
        Self {
            db_path: jobs.db_path.clone(),
            project_id: project_id.into(),
        }
    }

    /// Append terminal semantic job events into the persisted plan trace.
    ///
    /// Returns `true` when a semantic plan was found and updated. Non-semantic
    /// jobs, non-terminal statuses, and projects without a persisted plan are
    /// ignored and return `false`.
    pub fn record_event(&self, event: &JobEvent) -> Result<bool> {
        record_semantic_job_event(self.db_path.as_ref(), &self.project_id, event)
    }

    /// Control loop: re-invoke the planning pipeline over the project's
    /// current sidecars (after new analysis output landed).
    pub fn replan(&self) -> Result<bool> {
        replan_project(
            self.db_path.as_ref(),
            &self.project_id,
            SemanticPlanBuildConfig::default(),
        )
    }
}

/// Rebuild the persisted semantic plan from the project's current sidecars.
///
/// Loads every asset's `.rookmeta` sidecar, rebuilds the event graph, runs
/// the full planning pipeline, and persists the resulting package. The
/// previous package's override log and trace are carried forward so user
/// decisions and job history survive a re-plan. Returns `false` (and writes
/// nothing) when no sidecar with objects exists yet.
pub fn replan_project(
    db_path: &Path,
    project_id: &str,
    config: SemanticPlanBuildConfig,
) -> Result<bool> {
    let db = ProjectDb::open_or_create(db_path)?;
    let assets = db.list_assets(project_id)?;
    let sidecars: Vec<SemanticSidecar> = assets
        .iter()
        .filter_map(|asset| {
            let path = SemanticSidecar::path_for_proxy(&analysis_input_path(asset));
            SemanticSidecar::load(&path).ok()
        })
        .filter(|sc| !sc.objects.is_empty())
        .collect();
    if sidecars.is_empty() {
        return Ok(false);
    }

    let refs: Vec<&SemanticSidecar> = sidecars.iter().collect();
    let graph = EventGraph::build(&refs);
    let mut package = build_semantic_plan_package(&refs, &graph, config);

    if let Some(prev_json) = db.get_project_agent_plan_json(project_id)? {
        if let Ok(prev) = serde_json::from_value::<SemanticPlanPackage>(prev_json) {
            package.override_log = prev.override_log;
            let mut trace = prev.trace;
            trace.append(&mut package.trace);
            package.trace = trace;
        }
    }
    package.trace.push(
        PlanningTraceEvent::new(PlanningTraceStage::JobFeedback, "re-planned from sidecars")
            .with_metadata(serde_json::json!({
                "sidecar_count": sidecars.len(),
                "decision_count": package.edit_plan.decisions.len(),
            })),
    );

    db.upsert_project_agent_plan_json(project_id, &serde_json::to_value(&package)?)?;
    Ok(true)
}

pub fn forward_job_events_with_semantic_feedback(
    rx_events: Receiver<JobEvent>,
    feedback: SemanticJobFeedbackManager,
) -> Receiver<JobEvent> {
    let (tx_forwarded, rx_forwarded) = unbounded::<JobEvent>();
    thread::spawn(move || {
        while let Ok(event) = rx_events.recv() {
            let _ = feedback.record_event(&event);
            // Control loop: fresh analysis output changes the event graph,
            // so rebuild the plan before consumers see the Done event.
            if matches!(event.kind, JobKind::Analysis(_))
                && matches!(event.status, JobStatus::Done)
            {
                let _ = feedback.replan();
            }
            if tx_forwarded.send(event).is_err() {
                break;
            }
        }
    });
    rx_forwarded
}

pub fn record_semantic_job_event(
    db_path: &Path,
    project_id: &str,
    event: &JobEvent,
) -> Result<bool> {
    if !is_terminal_semantic_event(event) {
        return Ok(false);
    }

    let db = ProjectDb::open_or_create(db_path)?;
    let Some(plan_json) = db.get_project_agent_plan_json(project_id)? else {
        return Ok(false);
    };
    let mut package: SemanticPlanPackage = serde_json::from_value(plan_json)?;
    package.trace.push(semantic_job_trace_event(event));
    let updated = serde_json::to_value(package)?;
    db.upsert_project_agent_plan_json(project_id, &updated)?;
    Ok(true)
}

fn is_terminal_semantic_event(event: &JobEvent) -> bool {
    matches!(
        event.kind,
        JobKind::Analysis(_) | JobKind::Prerender(_)
    ) && matches!(
        &event.status,
        JobStatus::Done | JobStatus::Failed(_) | JobStatus::Canceled
    )
}

fn semantic_job_trace_event(event: &JobEvent) -> PlanningTraceEvent {
    let status = job_status_name(&event.status);
    let message = format!(
        "{} job {status}: {}",
        semantic_job_family(event.kind),
        event.kind.db_kind()
    );
    let mut metadata = serde_json::json!({
        "job_id": event.id,
        "asset_id": event.asset_id,
        "job_kind": event.kind.db_kind(),
        "status": status,
    });
    if let JobStatus::Failed(error) = &event.status {
        metadata["error"] = serde_json::Value::String(error.clone());
    }
    if let Some(kind) = event.kind.analysis_kind() {
        metadata["analysis_kind"] = serde_json::json!(kind);
    }
    if let Some(kind) = event.kind.prerender_kind() {
        metadata["prerender_kind"] = serde_json::json!(kind);
    }

    PlanningTraceEvent::new(PlanningTraceStage::JobFeedback, message).with_metadata(metadata)
}

fn semantic_job_family(kind: JobKind) -> &'static str {
    match kind {
        JobKind::Analysis(_) => "analysis",
        JobKind::Prerender(_) => "prerender",
        _ => "job",
    }
}

fn job_status_name(status: &JobStatus) -> &'static str {
    match status {
        JobStatus::Pending => "pending",
        JobStatus::Running => "running",
        JobStatus::Progress(_) => "progress",
        JobStatus::Done => "done",
        JobStatus::Failed(_) => "failed",
        JobStatus::Canceled => "canceled",
    }
}

fn job_spec_from_row(row: &JobRow) -> Option<JobSpec> {
    let kind = parse_job_kind(&row.kind)?;
    Some(JobSpec {
        asset_id: row.asset_id.clone(),
        kind,
        priority: row.priority,
    })
}

fn parse_job_kind(kind: &str) -> Option<JobKind> {
    match kind {
        "waveform" => Some(JobKind::Waveform),
        "thumbs" | "thumbnail" => Some(JobKind::Thumbnails),
        "proxy" => Some(JobKind::Proxy),
        "seekidx" | "seek_index" => Some(JobKind::SeekIndex),
        _ => parse_analysis_kind(kind)
            .map(JobKind::Analysis)
            .or_else(|| parse_prerender_kind(kind).map(JobKind::Prerender)),
    }
}

fn execute_job(db: &ProjectDb, spec: &JobSpec) -> Result<()> {
    if let JobKind::Prerender(kind) = spec.kind {
        return execute_prerender_job(kind);
    }

    let asset = db.get_asset(&spec.asset_id).context("load asset for job")?;
    let source_path = Path::new(&asset.src_abs);
    let cache_root = app_data_dir().join("cache");
    fs::create_dir_all(&cache_root)?;

    match spec.kind {
        JobKind::Waveform => {
            let waveform_dir = cache_root.join("waveforms");
            fs::create_dir_all(&waveform_dir)?;
            let out = waveform_dir.join(format!("{}-wf.bin", asset.id));
            let data = generate_waveform(source_path, 2048).context("generate waveform")?;
            let mut file = fs::File::create(&out)?;
            for sample in data {
                file.write_all(&sample.to_le_bytes())?;
            }
            db.update_asset_analysis(&asset.id, Some(out.as_path()), None, None, None)?;
        }
        JobKind::Thumbnails => {
            if !asset.kind.eq_ignore_ascii_case("video")
                && !asset.kind.eq_ignore_ascii_case("image")
            {
                return Err(anyhow!("thumbnail job requires video or image asset"));
            }
            let thumb_dir = cache_root.join("thumbnails");
            fs::create_dir_all(&thumb_dir)?;
            let out = thumb_dir.join(format!("{}-thumb.jpg", asset.id));
            let (width, height) = choose_thumb_dimensions(&asset);
            let capture_sec = choose_capture_time(&asset);
            generate_thumbnail(source_path, &out, capture_sec, width, height)
                .context("generate thumbnail")?;
            db.update_asset_analysis(&asset.id, None, Some(out.as_path()), None, None)?;
        }
        JobKind::Proxy => {
            if !asset.kind.eq_ignore_ascii_case("video") {
                return Err(anyhow!("proxy job requires video asset"));
            }
            let proxy_dir = cache_root.join("proxies");
            fs::create_dir_all(&proxy_dir)?;
            let out = proxy_dir.join(format!("{}-proxy.mp4", asset.id));
            let (width, height) = choose_proxy_dimensions(&asset);
            generate_proxy(source_path, &out, width, height, 6_000).context("generate proxy")?;
            db.update_asset_analysis(&asset.id, None, None, Some(out.as_path()), None)?;
        }
        JobKind::SeekIndex => {
            let idx_dir = cache_root.join("seek_index");
            fs::create_dir_all(&idx_dir)?;
            let out = idx_dir.join(format!("{}-seek.json", asset.id));
            fs::write(&out, b"{}")?;
            db.update_asset_analysis(&asset.id, None, None, None, Some(out.as_path()))?;
        }
        JobKind::Analysis(kind) => execute_analysis_job(&asset, kind)?,
        JobKind::Prerender(_) => unreachable!("prerender jobs return before asset lookup"),
    }

    Ok(())
}

fn execute_analysis_job(asset: &AssetRow, kind: AnalysisKind) -> Result<()> {
    if !asset.kind.eq_ignore_ascii_case("video")
        && !asset.kind.eq_ignore_ascii_case("audio")
        && kind != AnalysisKind::Embeddings
    {
        return Err(anyhow!("analysis job requires audio or video asset"));
    }
    match kind {
        AnalysisKind::SceneDetection => run_scene_detection(asset),
        AnalysisKind::SpeechToText => run_speech_to_text(asset),
        AnalysisKind::AudioEvents => run_audio_event_detection(asset),
        AnalysisKind::ObjectDetection => run_object_detection(asset),
        AnalysisKind::FaceClustering => run_face_clustering(asset),
        AnalysisKind::ActionRecognition => run_action_recognition(asset),
        AnalysisKind::EmotionAnalysis => run_emotion_analysis(asset),
        AnalysisKind::Embeddings => run_embedding_generation(asset),
    }
}

/// Directory for cached model weights of one analysis kind:
/// `<app data>/models/<kind>/`.
pub fn models_dir(kind: &str) -> PathBuf {
    app_data_dir().join("models").join(kind)
}

/// Native fps of the asset, defaulting to 30 when unknown (audio-only
/// assets still need a frame mapping for `FrameRange`).
fn asset_fps(asset: &AssetRow) -> f64 {
    match (asset.fps_num, asset.fps_den) {
        (Some(n), Some(d)) if n > 0 && d > 0 => n as f64 / d as f64,
        _ => 30.0,
    }
}

/// Load (or create) the asset's sidecar, refresh the source fingerprint,
/// merge one completed pass, and save atomically. Shared tail of every
/// analysis runner.
fn merge_analysis_pass(
    asset: &AssetRow,
    kind: AnalysisKind,
    model: &str,
    model_version: &str,
    objects: Vec<SemanticObject>,
) -> Result<()> {
    let sidecar_path = SemanticSidecar::path_for_proxy(&analysis_input_path(asset));
    let mut sidecar = load_or_new_sidecar(asset, &sidecar_path);
    sidecar.merge_pass(
        AnalysisPass {
            id: AnalysisPassId::next(),
            kind,
            model: model.into(),
            model_version: model_version.into(),
            completed_at: chrono::Utc::now(),
        },
        objects,
    );
    sidecar
        .save(&sidecar_path)
        .map_err(|e| anyhow!("save sidecar: {e}"))?;
    Ok(())
}

fn load_or_new_sidecar(asset: &AssetRow, sidecar_path: &Path) -> SemanticSidecar {
    let mut sidecar = SemanticSidecar::load(sidecar_path).unwrap_or_else(|_| {
        SemanticSidecar::new(semantic_asset_id(&asset.id), asset.src_abs.clone())
    });
    if let Ok(meta) = fs::metadata(&asset.src_abs) {
        sidecar.source_fingerprint = Some(FileFingerprint {
            size: meta.len(),
            mtime_ns: meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as i64)
                .unwrap_or(0),
        });
    }
    sidecar
}

/// True when the asset plausibly has an audio stream worth analyzing.
fn asset_has_audio(asset: &AssetRow, input: &Path) -> bool {
    match asset.audio_channels {
        Some(ch) => ch > 0,
        None => probe_media(input)
            .map(|m| m.audio_channels.unwrap_or(0) > 0)
            .unwrap_or(false),
    }
}

/// Scene-change threshold for ffmpeg's `select=gt(scene,N)` filter.
const SCENE_DETECTION_THRESHOLD: f32 = 0.4;
const SCENE_DETECTION_MODEL: &str = "ffmpeg-scene";
const SCENE_DETECTION_MODEL_VERSION: &str = "1";

/// Scene detection runner: ffmpeg scene filter on the proxy (falls back to
/// the source), shot boundaries merged into the asset's `.rookmeta` sidecar
/// as [`SemanticKind::Shot`] objects.
fn run_scene_detection(asset: &AssetRow) -> Result<()> {
    if !asset.kind.eq_ignore_ascii_case("video") {
        return Err(anyhow!("scene detection requires video asset"));
    }

    let analysis_input = analysis_input_path(asset);
    let fps = asset_fps(asset);
    let duration_s = asset
        .duration_seconds()
        .or_else(|| probe_media(&analysis_input).ok().and_then(|m| m.duration_seconds))
        .ok_or_else(|| anyhow!("unknown duration for asset {}", asset.id))?;

    let cuts = detect_scenes(&analysis_input, SCENE_DETECTION_THRESHOLD)
        .map_err(|e| anyhow!("scene detection failed: {e}"))?;

    // Shot spans: [0, cut1), [cut1, cut2), …, [cutN, duration).
    let mut starts = vec![0.0f64];
    starts.extend(cuts.into_iter().filter(|t| *t < duration_s));
    let semantic_asset_id = semantic_asset_id(&asset.id);
    let mut objects = Vec::with_capacity(starts.len());
    for (i, window) in starts.windows(2).enumerate() {
        objects.push(shot_object(semantic_asset_id, i, window[0], window[1], fps));
    }
    let last_start = *starts.last().expect("starts never empty");
    if duration_s > last_start {
        objects.push(shot_object(
            semantic_asset_id,
            starts.len() - 1,
            last_start,
            duration_s,
            fps,
        ));
    }

    merge_analysis_pass(
        asset,
        AnalysisKind::SceneDetection,
        SCENE_DETECTION_MODEL,
        SCENE_DETECTION_MODEL_VERSION,
        objects,
    )
}

fn shot_object(
    asset_id: rook_core::AssetId,
    index: usize,
    start_s: f64,
    end_s: f64,
    fps: f64,
) -> SemanticObject {
    let start_frame = (start_s * fps).round() as i64;
    let end_frame = ((end_s * fps).round() as i64).max(start_frame + 1);
    let mut obj = SemanticObject::new(
        SemanticKind::Shot,
        asset_id,
        FrameRange::new(start_frame, end_frame),
        format!("shot {}", index + 1),
        1.0,
        AnalysisPassId::nil(),
    );
    obj.time_s = Some((start_s, end_s));
    obj.attributes = serde_json::json!({
        "detector": SCENE_DETECTION_MODEL,
        "threshold": SCENE_DETECTION_THRESHOLD,
    });
    obj
}

/// Media file analysis runs on (and the sidecar lives next to): the proxy
/// when it exists on disk, the source otherwise.
fn analysis_input_path(asset: &AssetRow) -> PathBuf {
    asset
        .proxy_path
        .as_deref()
        .map(PathBuf::from)
        .filter(|p| p.is_file())
        .unwrap_or_else(|| PathBuf::from(&asset.src_abs))
}

/// Stable mapping from the project-db string asset id to the u64
/// [`rook_core::AssetId`] used inside sidecars (FNV-1a so re-analysis of the
/// same asset always lands in the same semantic id space).
fn semantic_asset_id(db_id: &str) -> rook_core::AssetId {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for byte in db_id.as_bytes() {
        hash ^= u64::from(*byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    rook_core::AssetId::from_u64(hash)
}

// ── Speech-to-text (whisper.cpp CLI) ────────────────────────────────────

const STT_MODEL_VERSION: &str = "1";
/// Override the whisper.cpp binary location.
pub const WHISPER_BIN_ENV: &str = "ROOK_WHISPER_BIN";
/// Override the whisper GGML model file location.
pub const WHISPER_MODEL_ENV: &str = "ROOK_WHISPER_MODEL";

fn whisper_binary() -> Option<PathBuf> {
    if let Ok(bin) = std::env::var(WHISPER_BIN_ENV) {
        let p = PathBuf::from(bin);
        if p.is_file() {
            return Some(p);
        }
    }
    ["whisper-cli", "whisper-cpp", "whisper"]
        .iter()
        .find_map(|name| which_binary(name))
}

fn which_binary(name: &str) -> Option<PathBuf> {
    let paths = std::env::var_os("PATH")?;
    std::env::split_paths(&paths)
        .map(|dir| dir.join(name))
        .find(|p| p.is_file())
}

fn whisper_model() -> Option<PathBuf> {
    if let Ok(model) = std::env::var(WHISPER_MODEL_ENV) {
        let p = PathBuf::from(model);
        if p.is_file() {
            return Some(p);
        }
    }
    let dir = models_dir("speech_to_text");
    let mut candidates: Vec<PathBuf> = fs::read_dir(&dir)
        .ok()?
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|ext| ext == "bin"))
        .collect();
    candidates.sort();
    candidates.into_iter().next()
}

/// One transcript segment out of whisper.cpp's `-oj` JSON output.
#[derive(Debug, Clone, PartialEq)]
struct WhisperSegment {
    start_s: f64,
    end_s: f64,
    text: String,
}

/// Parse whisper.cpp JSON output (`{"transcription": [{"offsets": {"from":
/// ms, "to": ms}, "text": "…"}, …]}`). Empty/whitespace segments dropped.
fn parse_whisper_transcript(json: &str) -> Result<Vec<WhisperSegment>> {
    let value: serde_json::Value = serde_json::from_str(json).context("parse whisper JSON")?;
    let segments = value
        .get("transcription")
        .and_then(|t| t.as_array())
        .ok_or_else(|| anyhow!("whisper JSON missing 'transcription' array"))?;

    let mut out = Vec::new();
    for seg in segments {
        let text = seg
            .get("text")
            .and_then(|t| t.as_str())
            .unwrap_or_default()
            .trim()
            .to_string();
        if text.is_empty() {
            continue;
        }
        let from_ms = seg
            .pointer("/offsets/from")
            .and_then(|v| v.as_f64())
            .unwrap_or(0.0);
        let to_ms = seg
            .pointer("/offsets/to")
            .and_then(|v| v.as_f64())
            .unwrap_or(from_ms);
        out.push(WhisperSegment {
            start_s: from_ms / 1000.0,
            end_s: (to_ms / 1000.0).max(from_ms / 1000.0),
            text,
        });
    }
    Ok(out)
}

/// STT runner: extract 16kHz mono WAV, run whisper.cpp CLI with JSON
/// output, one [`SemanticKind::Dialogue`] object per transcript segment.
fn run_speech_to_text(asset: &AssetRow) -> Result<()> {
    let analysis_input = analysis_input_path(asset);
    if !asset_has_audio(asset, &analysis_input) {
        // No audio stream: a valid, empty result — not a failure.
        return merge_analysis_pass(
            asset,
            AnalysisKind::SpeechToText,
            "whisper.cpp",
            STT_MODEL_VERSION,
            Vec::new(),
        );
    }

    let bin = whisper_binary().ok_or_else(|| {
        anyhow!(
            "whisper.cpp binary not found — install whisper.cpp (provides whisper-cli) \
             or set {WHISPER_BIN_ENV}"
        )
    })?;
    let model = whisper_model().ok_or_else(|| {
        anyhow!(
            "no whisper GGML model — place e.g. ggml-base.en.bin in {} or set {} \
             (models: https://huggingface.co/ggerganov/whisper.cpp)",
            models_dir("speech_to_text").display(),
            WHISPER_MODEL_ENV
        )
    })?;

    let work_dir = std::env::temp_dir().join(format!("rook-stt-{}", Uuid::new_v4()));
    fs::create_dir_all(&work_dir)?;
    let wav = work_dir.join("audio.wav");
    let result = (|| -> Result<Vec<WhisperSegment>> {
        extract_audio_wav16k(&analysis_input, &wav)
            .map_err(|e| anyhow!("extract audio: {e}"))?;
        let out_prefix = work_dir.join("transcript");
        let output = std::process::Command::new(&bin)
            .arg("-m")
            .arg(&model)
            .arg("-f")
            .arg(&wav)
            .arg("-oj")
            .arg("-of")
            .arg(&out_prefix)
            .arg("-np")
            .output()
            .context("run whisper.cpp")?;
        if !output.status.success() {
            return Err(anyhow!(
                "whisper.cpp failed: {}",
                String::from_utf8_lossy(&output.stderr)
            ));
        }
        let json = fs::read_to_string(out_prefix.with_extension("json"))
            .context("read whisper JSON output")?;
        parse_whisper_transcript(&json)
    })();
    let _ = fs::remove_dir_all(&work_dir);
    let segments = result?;

    let fps = asset_fps(asset);
    let asset_sem_id = semantic_asset_id(&asset.id);
    let model_name = model
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "whisper.cpp".to_string());
    let objects = segments
        .into_iter()
        .map(|seg| {
            let start_frame = (seg.start_s * fps).round() as i64;
            let end_frame = ((seg.end_s * fps).round() as i64).max(start_frame + 1);
            let mut obj = SemanticObject::new(
                SemanticKind::Dialogue,
                asset_sem_id,
                FrameRange::new(start_frame, end_frame),
                seg.text.chars().take(80).collect::<String>(),
                0.9,
                AnalysisPassId::nil(),
            );
            obj.time_s = Some((seg.start_s, seg.end_s));
            obj.attributes = serde_json::json!({ "text": seg.text });
            obj
        })
        .collect();

    merge_analysis_pass(
        asset,
        AnalysisKind::SpeechToText,
        &model_name,
        STT_MODEL_VERSION,
        objects,
    )
}

// ── Audio events (ffmpeg silencedetect + ebur128) ───────────────────────

const AUDIO_EVENTS_MODEL: &str = "ffmpeg-audio-events";
const AUDIO_EVENTS_MODEL_VERSION: &str = "1";
const SILENCE_NOISE_FLOOR_DB: f32 = -35.0;
const SILENCE_MIN_DURATION_S: f64 = 0.5;
/// Momentary loudness this far above the clip median counts as "loud".
const LOUD_DELTA_LUFS: f64 = 10.0;
const LOUD_MIN_DURATION_S: f64 = 0.3;

/// Audio events runner (heuristic v1, no neural model): silent spans via
/// `silencedetect`, loud spans via `ebur128` momentary loudness sitting
/// `LOUD_DELTA_LUFS` above the clip median. A classifier model (YAMNet
/// or similar) can supersede this pass later through `merge_pass`.
fn run_audio_event_detection(asset: &AssetRow) -> Result<()> {
    let analysis_input = analysis_input_path(asset);
    if !asset_has_audio(asset, &analysis_input) {
        return merge_analysis_pass(
            asset,
            AnalysisKind::AudioEvents,
            AUDIO_EVENTS_MODEL,
            AUDIO_EVENTS_MODEL_VERSION,
            Vec::new(),
        );
    }

    let fps = asset_fps(asset);
    let asset_sem_id = semantic_asset_id(&asset.id);
    let mut objects = Vec::new();

    let silences =
        detect_silence(&analysis_input, SILENCE_NOISE_FLOOR_DB, SILENCE_MIN_DURATION_S)
            .map_err(|e| anyhow!("silence detection failed: {e}"))?;
    for (start_s, end_s) in silences {
        objects.push(audio_event_object(
            asset_sem_id,
            "silence",
            start_s,
            end_s,
            fps,
            0.95,
            serde_json::json!({
                "event_type": "silence",
                "noise_floor_db": SILENCE_NOISE_FLOOR_DB,
            }),
        ));
    }

    let loudness = measure_loudness(&analysis_input)
        .map_err(|e| anyhow!("loudness measurement failed: {e}"))?;
    for (start_s, end_s, peak) in loud_spans(&loudness, LOUD_DELTA_LUFS, LOUD_MIN_DURATION_S) {
        objects.push(audio_event_object(
            asset_sem_id,
            "loud",
            start_s,
            end_s,
            fps,
            0.8,
            serde_json::json!({ "event_type": "loud", "peak_lufs": peak }),
        ));
    }

    merge_analysis_pass(
        asset,
        AnalysisKind::AudioEvents,
        AUDIO_EVENTS_MODEL,
        AUDIO_EVENTS_MODEL_VERSION,
        objects,
    )
}

fn audio_event_object(
    asset_id: rook_core::AssetId,
    label: &str,
    start_s: f64,
    end_s: f64,
    fps: f64,
    confidence: f32,
    attributes: serde_json::Value,
) -> SemanticObject {
    let start_frame = (start_s * fps).round() as i64;
    let end_frame = ((end_s * fps).round() as i64).max(start_frame + 1);
    let mut obj = SemanticObject::new(
        SemanticKind::AudioEvent,
        asset_id,
        FrameRange::new(start_frame, end_frame),
        label,
        confidence,
        AnalysisPassId::nil(),
    );
    obj.time_s = Some((start_s, end_s));
    obj.attributes = attributes;
    obj
}

/// Contiguous spans where momentary loudness sits at least `delta_lufs`
/// above the clip median. Returns `(start_s, end_s, peak_lufs)`.
fn loud_spans(samples: &[(f64, f64)], delta_lufs: f64, min_duration_s: f64) -> Vec<(f64, f64, f64)> {
    if samples.len() < 4 {
        return Vec::new();
    }
    let mut sorted: Vec<f64> = samples.iter().map(|(_, m)| *m).collect();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let median = sorted[sorted.len() / 2];
    let threshold = median + delta_lufs;

    let mut spans = Vec::new();
    let mut open: Option<(f64, f64, f64)> = None; // (start, last_t, peak)
    for &(t, m) in samples {
        if m >= threshold {
            open = match open {
                Some((start, _, peak)) => Some((start, t, peak.max(m))),
                None => Some((t, t, m)),
            };
        } else if let Some((start, last_t, peak)) = open.take() {
            if last_t - start >= min_duration_s {
                spans.push((start, last_t, peak));
            }
        }
    }
    if let Some((start, last_t, peak)) = open {
        if last_t - start >= min_duration_s {
            spans.push((start, last_t, peak));
        }
    }
    spans
}

// ── Action recognition (ffmpeg motion heuristic v1) ─────────────────────

const ACTION_MODEL: &str = "ffmpeg-motion";
const ACTION_MODEL_VERSION: &str = "1";
/// Window over which per-frame scene scores are averaged.
const ACTION_WINDOW_S: f64 = 0.5;
/// Mean scene score below this is a static span. ffmpeg's scene score is
/// motion-estimated SAD, so its scale is small: a locked-off shot measures
/// ~0.0000x, full-frame noise only ~0.003, a hard cut >0.3.
const ACTION_STATIC_MAX: f64 = 0.0002;
/// Mean scene score at or above this is a high-motion span.
const ACTION_MOTION_MIN: f64 = 0.002;

/// Action recognition runner (heuristic v1, no neural model): classifies
/// motion intensity from per-frame scene scores into "static" and
/// "high motion" [`SemanticKind::Action`] spans. Windows between the two
/// thresholds produce nothing. A VideoMAE/TimeSformer pass can supersede
/// this through `merge_pass` later.
fn run_action_recognition(asset: &AssetRow) -> Result<()> {
    if !asset.kind.eq_ignore_ascii_case("video") {
        return merge_analysis_pass(
            asset,
            AnalysisKind::ActionRecognition,
            ACTION_MODEL,
            ACTION_MODEL_VERSION,
            Vec::new(),
        );
    }

    let analysis_input = analysis_input_path(asset);
    let samples =
        measure_motion(&analysis_input).map_err(|e| anyhow!("motion measurement failed: {e}"))?;
    let fps = asset_fps(asset);
    let asset_sem_id = semantic_asset_id(&asset.id);

    let objects = motion_spans(&samples, ACTION_WINDOW_S)
        .into_iter()
        .map(|(label, start_s, end_s, mean_score)| {
            let start_frame = (start_s * fps).round() as i64;
            let end_frame = ((end_s * fps).round() as i64).max(start_frame + 1);
            let mut obj = SemanticObject::new(
                SemanticKind::Action,
                asset_sem_id,
                FrameRange::new(start_frame, end_frame),
                label,
                0.6,
                AnalysisPassId::nil(),
            );
            obj.time_s = Some((start_s, end_s));
            obj.attributes = serde_json::json!({
                "action": label,
                "mean_scene_score": mean_score,
                "detector": ACTION_MODEL,
            });
            obj
        })
        .collect();

    merge_analysis_pass(
        asset,
        AnalysisKind::ActionRecognition,
        ACTION_MODEL,
        ACTION_MODEL_VERSION,
        objects,
    )
}

/// Bucket per-frame scene scores into windows, classify each window as
/// static / high-motion / neither, and merge adjacent same-label windows.
/// Returns `(label, start_s, end_s, mean_score)`.
fn motion_spans(samples: &[(f64, f64)], window_s: f64) -> Vec<(&'static str, f64, f64, f64)> {
    if samples.is_empty() {
        return Vec::new();
    }

    // Window means over frame scores.
    let mut windows: Vec<(f64, f64, f64)> = Vec::new(); // (start, end, mean)
    let mut w_start = samples[0].0;
    let mut sum = 0.0;
    let mut count = 0usize;
    let mut last_t = w_start;
    for &(t, score) in samples {
        if t - w_start >= window_s && count > 0 {
            windows.push((w_start, t, sum / count as f64));
            w_start = t;
            sum = 0.0;
            count = 0;
        }
        sum += score;
        count += 1;
        last_t = t;
    }
    if count > 0 && last_t > w_start {
        windows.push((w_start, last_t, sum / count as f64));
    }

    // Classify and merge adjacent same-label windows.
    let mut spans: Vec<(&'static str, f64, f64, f64, usize)> = Vec::new(); // + window count
    for (start, end, mean) in windows {
        let label = if mean < ACTION_STATIC_MAX {
            "static"
        } else if mean >= ACTION_MOTION_MIN {
            "high motion"
        } else {
            continue;
        };
        match spans.last_mut() {
            Some((prev_label, _, prev_end, prev_mean, n))
                if *prev_label == label && (start - *prev_end).abs() < window_s =>
            {
                *prev_end = end;
                *prev_mean = (*prev_mean * *n as f64 + mean) / (*n as f64 + 1.0);
                *n += 1;
            }
            _ => spans.push((label, start, end, mean, 1)),
        }
    }
    spans
        .into_iter()
        .map(|(label, start, end, mean, _)| (label, start, end, mean))
        .collect()
}

// ── Object detection (YOLOv8 via ONNX) ──────────────────────────────────

const OBJECT_DETECTION_MODEL: &str = "yolov8n";
const OBJECT_DETECTION_MODEL_VERSION: &str = "1";
/// Override the YOLOv8 ONNX weights location.
pub const YOLO_MODEL_ENV: &str = "ROOK_YOLO_MODEL";
const YOLO_DOWNLOAD_URL: &str =
    "https://github.com/CVHub520/X-AnyLabeling/releases/download/v0.1.0/yolov8n.onnx";
/// Keyframe sampling cadence for detection.
const DETECTION_SAMPLE_INTERVAL_S: f64 = 1.0;
const OBJECT_MIN_CONFIDENCE: f32 = 0.35;

/// Resolve the YOLOv8 weights, downloading into the models cache on first
/// use (roadmap pattern: weights stored once under `models/<kind>/`).
fn yolo_model_path() -> Result<PathBuf> {
    if let Ok(p) = std::env::var(YOLO_MODEL_ENV) {
        let p = PathBuf::from(p);
        if p.is_file() {
            return Ok(p);
        }
    }
    let path = models_dir("object_detection").join("yolov8n.onnx");
    if path.is_file() {
        return Ok(path);
    }
    fs::create_dir_all(path.parent().expect("models dir has parent"))?;
    let tmp = path.with_extension("onnx.partial");
    let status = std::process::Command::new("curl")
        .arg("-sSL")
        .arg("--fail")
        .arg("--max-time")
        .arg("300")
        .arg("-o")
        .arg(&tmp)
        .arg(YOLO_DOWNLOAD_URL)
        .status();
    match status {
        Ok(s) if s.success() => {
            fs::rename(&tmp, &path)?;
            Ok(path)
        }
        _ => {
            let _ = fs::remove_file(&tmp);
            Err(anyhow!(
                "yolov8n.onnx not found and download failed — place it at {} \
                 (source: {YOLO_DOWNLOAD_URL}) or set {YOLO_MODEL_ENV}",
                path.display()
            ))
        }
    }
}

/// Sample times (seconds) for keyframe detection: one per interval,
/// centered in each interval.
fn detection_sample_times(duration_s: f64) -> Vec<f64> {
    let mut times = Vec::new();
    let mut t = DETECTION_SAMPLE_INTERVAL_S / 2.0;
    while t < duration_s {
        times.push(t);
        t += DETECTION_SAMPLE_INTERVAL_S;
    }
    if times.is_empty() && duration_s > 0.0 {
        times.push(duration_s / 2.0);
    }
    times
}

/// Per-sample YOLO detections over the whole clip:
/// `(sample_time_s, detections)`.
fn detect_over_samples(
    asset: &AssetRow,
    duration_s: f64,
) -> Result<Vec<(f64, Vec<rook_models::Detection>)>> {
    let analysis_input = analysis_input_path(asset);
    let (src_w, src_h) = match (asset.width, asset.height) {
        (Some(w), Some(h)) if w > 0 && h > 0 => (w as u32, h as u32),
        _ => probe_media(&analysis_input)
            .ok()
            .and_then(|m| Some((m.width?, m.height?)))
            .unwrap_or((1920, 1080)),
    };

    let mut model = rook_models::YoloModel::load(&yolo_model_path()?)?;
    let mut samples = Vec::new();
    for t in detection_sample_times(duration_s) {
        let rgb = extract_frame_rgb_letterbox(&analysis_input, t, rook_models::YOLO_INPUT_SIZE)
            .map_err(|e| anyhow!("frame extraction at {t:.2}s failed: {e}"))?;
        let detections = model.detect(&rgb, src_w, src_h)?;
        samples.push((t, detections));
    }
    Ok(samples)
}

/// Object detection runner: YOLOv8n on keyframes sampled once per second,
/// consecutive samples of the same class merged into one
/// [`SemanticKind::Object`] span.
fn run_object_detection(asset: &AssetRow) -> Result<()> {
    if !asset.kind.eq_ignore_ascii_case("video") {
        return merge_analysis_pass(
            asset,
            AnalysisKind::ObjectDetection,
            OBJECT_DETECTION_MODEL,
            OBJECT_DETECTION_MODEL_VERSION,
            Vec::new(),
        );
    }
    let duration_s = asset
        .duration_seconds()
        .ok_or_else(|| anyhow!("unknown duration for asset {}", asset.id))?;
    let samples = detect_over_samples(asset, duration_s)?;
    let fps = asset_fps(asset);
    let asset_sem_id = semantic_asset_id(&asset.id);

    // Best detection per (class, sample).
    let mut per_class: std::collections::HashMap<usize, Vec<(f64, f32, (f32, f32, f32, f32))>> =
        std::collections::HashMap::new();
    for (t, detections) in &samples {
        let mut best: std::collections::HashMap<usize, &rook_models::Detection> =
            std::collections::HashMap::new();
        for det in detections {
            if det.confidence < OBJECT_MIN_CONFIDENCE {
                continue;
            }
            let slot = best.entry(det.class_id).or_insert(det);
            if det.confidence > slot.confidence {
                *slot = det;
            }
        }
        for (class_id, det) in best {
            per_class.entry(class_id).or_default().push((
                *t,
                det.confidence,
                det.box_normalized,
            ));
        }
    }

    let mut objects = Vec::new();
    for (class_id, mut hits) in per_class {
        hits.sort_by(|a, b| a.0.total_cmp(&b.0));
        let class_name = rook_models::COCO_CLASSES
            .get(class_id)
            .copied()
            .unwrap_or("object");
        for run in contiguous_runs(&hits, DETECTION_SAMPLE_INTERVAL_S * 1.5) {
            let start_s = (run[0].0 - DETECTION_SAMPLE_INTERVAL_S / 2.0).max(0.0);
            let end_s =
                (run[run.len() - 1].0 + DETECTION_SAMPLE_INTERVAL_S / 2.0).min(duration_s);
            let best = run
                .iter()
                .max_by(|a, b| a.1.total_cmp(&b.1))
                .expect("run is non-empty");
            let start_frame = (start_s * fps).round() as i64;
            let end_frame = ((end_s * fps).round() as i64).max(start_frame + 1);
            let mut obj = SemanticObject::new(
                SemanticKind::Object,
                asset_sem_id,
                FrameRange::new(start_frame, end_frame),
                class_name,
                best.1,
                AnalysisPassId::nil(),
            );
            obj.time_s = Some((start_s, end_s));
            obj.attributes = serde_json::json!({
                "class_id": class_id,
                "bbox": [best.2.0, best.2.1, best.2.2, best.2.3],
                "sample_count": run.len(),
                "detector": OBJECT_DETECTION_MODEL,
            });
            objects.push(obj);
        }
    }

    merge_analysis_pass(
        asset,
        AnalysisKind::ObjectDetection,
        OBJECT_DETECTION_MODEL,
        OBJECT_DETECTION_MODEL_VERSION,
        objects,
    )
}

/// Split time-sorted hits into runs whose consecutive gaps stay within
/// `max_gap_s`.
fn contiguous_runs<T>(hits: &[(f64, f32, T)], max_gap_s: f64) -> Vec<&[(f64, f32, T)]> {
    let mut runs = Vec::new();
    let mut start = 0usize;
    for i in 1..hits.len() {
        if hits[i].0 - hits[i - 1].0 > max_gap_s {
            runs.push(&hits[start..i]);
            start = i;
        }
    }
    if start < hits.len() {
        runs.push(&hits[start..]);
    }
    runs
}

// ── Face clustering (person appearance v1) ──────────────────────────────

const FACE_CLUSTERING_MODEL: &str = "yolov8n-person+color-hist";
const FACE_CLUSTERING_MODEL_VERSION: &str = "1";
const PERSON_MIN_CONFIDENCE: f32 = 0.4;
/// Cosine similarity required to join an existing appearance cluster.
const PERSON_CLUSTER_SIMILARITY: f32 = 0.90;

/// Face/person clustering runner (heuristic v1): YOLOv8n person boxes per
/// sampled keyframe, each crop summarized as a 64-dim color histogram and
/// greedily clustered by cosine similarity (appearance, not face identity).
/// Each cluster becomes [`SemanticKind::Person`] spans with cross-span
/// [`RelationKind::SameEntity`] edges. A face-embedding model (ArcFace)
/// can supersede this pass later.
fn run_face_clustering(asset: &AssetRow) -> Result<()> {
    if !asset.kind.eq_ignore_ascii_case("video") {
        return merge_analysis_pass(
            asset,
            AnalysisKind::FaceClustering,
            FACE_CLUSTERING_MODEL,
            FACE_CLUSTERING_MODEL_VERSION,
            Vec::new(),
        );
    }
    let duration_s = asset
        .duration_seconds()
        .ok_or_else(|| anyhow!("unknown duration for asset {}", asset.id))?;
    let samples = detect_over_samples(asset, duration_s)?;
    let fps = asset_fps(asset);
    let asset_sem_id = semantic_asset_id(&asset.id);

    // (time, appearance histogram) per person detection. Crops come from
    // the letterboxed inference frame, so re-extract it per sample.
    let analysis_input = analysis_input_path(asset);
    let mut appearances: Vec<(f64, [f32; EMBEDDING_DIM])> = Vec::new();
    for (t, detections) in &samples {
        let persons: Vec<_> = detections
            .iter()
            .filter(|d| d.class_id == 0 && d.confidence >= PERSON_MIN_CONFIDENCE)
            .collect();
        if persons.is_empty() {
            continue;
        }
        let rgb = extract_frame_rgb_letterbox(&analysis_input, *t, rook_models::YOLO_INPUT_SIZE)
            .map_err(|e| anyhow!("frame extraction at {t:.2}s failed: {e}"))?;
        for det in persons {
            let crop = crop_rgb(
                &rgb,
                rook_models::YOLO_INPUT_SIZE as usize,
                det.box_letterbox,
            );
            if crop.is_empty() {
                continue;
            }
            appearances.push((*t, color_histogram_64(&crop)));
        }
    }

    // Greedy appearance clustering by cosine similarity.
    let mut clusters: Vec<(Vec<f32>, Vec<f64>)> = Vec::new(); // (centroid, member times)
    for (t, hist) in &appearances {
        let best = clusters
            .iter_mut()
            .map(|c| (cosine(&c.0, hist), c))
            .max_by(|a, b| a.0.total_cmp(&b.0));
        match best {
            Some((sim, cluster)) if sim >= PERSON_CLUSTER_SIMILARITY => {
                let n = cluster.1.len() as f32;
                for (c, h) in cluster.0.iter_mut().zip(hist.iter()) {
                    *c = (*c * n + h) / (n + 1.0);
                }
                cluster.1.push(*t);
            }
            _ => clusters.push((hist.to_vec(), vec![*t])),
        }
    }

    let mut objects = Vec::new();
    for (cluster_id, (_, mut times)) in clusters.into_iter().enumerate() {
        times.sort_by(|a, b| a.total_cmp(b));
        times.dedup();
        let hits: Vec<(f64, f32, ())> = times.iter().map(|t| (*t, 1.0f32, ())).collect();
        let mut first_span_id: Option<rook_semantic::SemanticObjectId> = None;
        for run in contiguous_runs(&hits, DETECTION_SAMPLE_INTERVAL_S * 2.5) {
            let start_s = (run[0].0 - DETECTION_SAMPLE_INTERVAL_S / 2.0).max(0.0);
            let end_s =
                (run[run.len() - 1].0 + DETECTION_SAMPLE_INTERVAL_S / 2.0).min(duration_s);
            let start_frame = (start_s * fps).round() as i64;
            let end_frame = ((end_s * fps).round() as i64).max(start_frame + 1);
            let mut obj = SemanticObject::new(
                SemanticKind::Person,
                asset_sem_id,
                FrameRange::new(start_frame, end_frame),
                format!("person {}", cluster_id + 1),
                0.6,
                AnalysisPassId::nil(),
            );
            obj.time_s = Some((start_s, end_s));
            obj.attributes = serde_json::json!({
                "cluster_id": cluster_id,
                "sample_count": run.len(),
                "detector": FACE_CLUSTERING_MODEL,
            });
            match first_span_id {
                None => first_span_id = Some(obj.id),
                Some(first) => obj.relations.push(rook_semantic::Relation {
                    kind: rook_semantic::RelationKind::SameEntity,
                    target: first,
                    confidence: 0.6,
                }),
            }
            objects.push(obj);
        }
    }

    merge_analysis_pass(
        asset,
        AnalysisKind::FaceClustering,
        FACE_CLUSTERING_MODEL,
        FACE_CLUSTERING_MODEL_VERSION,
        objects,
    )
}

/// Crop a letterbox-space box out of a square RGB24 frame.
fn crop_rgb(rgb: &[u8], size: usize, bbox: (f32, f32, f32, f32)) -> Vec<u8> {
    let x1 = (bbox.0.max(0.0) as usize).min(size);
    let y1 = (bbox.1.max(0.0) as usize).min(size);
    let x2 = (bbox.2.max(0.0) as usize).min(size);
    let y2 = (bbox.3.max(0.0) as usize).min(size);
    if x2 <= x1 || y2 <= y1 {
        return Vec::new();
    }
    let mut out = Vec::with_capacity((x2 - x1) * (y2 - y1) * 3);
    for y in y1..y2 {
        let row = &rgb[(y * size + x1) * 3..(y * size + x2) * 3];
        out.extend_from_slice(row);
    }
    out
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    let dot: f32 = a.iter().zip(b).map(|(x, y)| x * y).sum();
    let na: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
    let nb: f32 = b.iter().map(|x| x * x).sum::<f32>().sqrt();
    if na == 0.0 || nb == 0.0 {
        0.0
    } else {
        dot / (na * nb)
    }
}

// ── Emotion analysis (text lexicon over dialogue v1) ────────────────────

const EMOTION_MODEL: &str = "text-lexicon";
const EMOTION_MODEL_VERSION: &str = "1";

const EMOTION_LEXICON: &[(&str, &[&str])] = &[
    (
        "joy",
        &[
            "happy", "great", "love", "wonderful", "awesome", "laugh", "amazing", "excited",
            "fantastic", "glad",
        ],
    ),
    (
        "sadness",
        &[
            "sad", "sorry", "miss", "cry", "crying", "unfortunately", "lost", "lonely", "grief",
        ],
    ),
    (
        "anger",
        &["angry", "hate", "furious", "mad", "annoyed", "outrageous", "damn"],
    ),
    (
        "fear",
        &["afraid", "scared", "terrified", "worried", "nervous", "panic", "danger"],
    ),
    (
        "surprise",
        &["wow", "incredible", "unbelievable", "surprised", "shocking", "suddenly"],
    ),
];

/// Best lexicon match for a transcript: `(emotion, hit_count)`.
fn classify_emotion(text: &str) -> Option<(&'static str, usize)> {
    let lower = text.to_lowercase();
    let words: Vec<&str> = lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    EMOTION_LEXICON
        .iter()
        .map(|(emotion, keywords)| {
            let hits = words.iter().filter(|w| keywords.contains(*w)).count();
            (*emotion, hits)
        })
        .filter(|(_, hits)| *hits > 0)
        .max_by_key(|(_, hits)| *hits)
}

/// Emotion analysis runner (heuristic v1, no neural model): keyword lexicon
/// over the STT pass's dialogue transcripts. One [`SemanticKind::Emotion`]
/// object per dialogue segment with a lexicon hit. Runs after STT in
/// `DEFAULT_ANALYSIS_ORDER`; without dialogue the pass is valid and empty.
/// A face/voice emotion model can supersede this through `merge_pass`.
fn run_emotion_analysis(asset: &AssetRow) -> Result<()> {
    let analysis_input = analysis_input_path(asset);
    let sidecar_path = SemanticSidecar::path_for_proxy(&analysis_input);
    let sidecar = SemanticSidecar::load(&sidecar_path)
        .unwrap_or_else(|_| SemanticSidecar::new(semantic_asset_id(&asset.id), asset.src_abs.clone()));

    let objects: Vec<SemanticObject> = sidecar
        .objects_of_kind(SemanticKind::Dialogue)
        .into_iter()
        .filter_map(|dialogue| {
            let text = dialogue.attributes.get("text")?.as_str()?;
            let (emotion, hits) = classify_emotion(text)?;
            let mut obj = SemanticObject::new(
                SemanticKind::Emotion,
                dialogue.source_asset_id,
                dialogue.range,
                emotion,
                (0.5 + 0.1 * hits as f32).min(0.8),
                AnalysisPassId::nil(),
            );
            obj.time_s = dialogue.time_s;
            obj.attributes = serde_json::json!({
                "emotion_label": emotion,
                "source": "text",
                "keyword_hits": hits,
                "dialogue_object": dialogue.id,
            });
            Some(obj)
        })
        .collect();

    merge_analysis_pass(
        asset,
        AnalysisKind::EmotionAnalysis,
        EMOTION_MODEL,
        EMOTION_MODEL_VERSION,
        objects,
    )
}

// ── Embeddings (visual v1: color histogram per shot) ────────────────────

const EMBEDDING_MODEL: &str = "color-hist-64";
const EMBEDDING_MODEL_VERSION: &str = "1";
const EMBEDDING_DIM: usize = 64;
/// Frame is sampled at this square size for the histogram.
const EMBEDDING_SAMPLE_SIZE: u32 = 32;

/// Out-of-line vector file for one asset + model (raw f32 LE, row-major):
/// `<analysis input>.<model>.rookvec`.
pub fn rookvec_path(analysis_input: &Path, model: &str) -> PathBuf {
    let mut os = analysis_input.as_os_str().to_owned();
    os.push(".");
    os.push(model);
    os.push(".rookvec");
    PathBuf::from(os)
}

/// Embeddings runner (visual v1, no neural model): one 64-dim 4×4×4 RGB
/// color histogram per existing Shot object, sampled at the shot midpoint.
/// Vectors go out-of-line into a `.rookvec` file; each shot gets an
/// [`EmbeddingRef`] pointing at its row. A CLIP pass can supersede this by
/// model name later. Runs last in `DEFAULT_ANALYSIS_ORDER` so shots exist.
fn run_embedding_generation(asset: &AssetRow) -> Result<()> {
    if !asset.kind.eq_ignore_ascii_case("video") && !asset.kind.eq_ignore_ascii_case("image") {
        // Audio/text embeddings need their own models; nothing to do yet.
        return merge_analysis_pass(
            asset,
            AnalysisKind::Embeddings,
            EMBEDDING_MODEL,
            EMBEDDING_MODEL_VERSION,
            Vec::new(),
        );
    }

    let analysis_input = analysis_input_path(asset);
    let fps = asset_fps(asset);
    let sidecar_path = SemanticSidecar::path_for_proxy(&analysis_input);
    let mut sidecar = load_or_new_sidecar(asset, &sidecar_path);

    // Sample midpoints of all Shot objects (scene detection runs first in
    // DEFAULT_ANALYSIS_ORDER); empty when scene detection hasn't run.
    let targets: Vec<(rook_semantic::SemanticObjectId, f64)> = sidecar
        .objects
        .iter()
        .filter(|o| o.kind == SemanticKind::Shot)
        .map(|o| {
            let mid = match o.time_s {
                Some((start, end)) => (start + end) / 2.0,
                None => (o.range.start_frame + o.range.end_frame) as f64 / 2.0 / fps,
            };
            (o.id, mid)
        })
        .collect();

    let mut vectors: Vec<f32> = Vec::with_capacity(targets.len() * EMBEDDING_DIM);
    let mut rows: Vec<(rook_semantic::SemanticObjectId, u64)> = Vec::new();
    for (object_id, mid_s) in &targets {
        let rgb = extract_frame_rgb(
            &analysis_input,
            *mid_s,
            EMBEDDING_SAMPLE_SIZE,
            EMBEDDING_SAMPLE_SIZE,
        )
        .map_err(|e| anyhow!("frame extraction at {mid_s:.2}s failed: {e}"))?;
        rows.push((*object_id, (rows.len()) as u64));
        vectors.extend(color_histogram_64(&rgb));
    }

    let vec_path = rookvec_path(&analysis_input, EMBEDDING_MODEL);
    let mut file = fs::File::create(&vec_path).context("create .rookvec")?;
    for v in &vectors {
        file.write_all(&v.to_le_bytes())?;
    }

    for (object_id, row) in rows {
        if let Some(obj) = sidecar.objects.iter_mut().find(|o| o.id == object_id) {
            obj.embeddings.retain(|r| r.model != EMBEDDING_MODEL);
            obj.embeddings.push(EmbeddingRef {
                modality: Modality::Visual,
                model: EMBEDDING_MODEL.to_string(),
                dim: EMBEDDING_DIM as u32,
                row,
            });
        }
    }
    // Record the pass itself (owns no objects — it annotates existing ones).
    sidecar.merge_pass(
        AnalysisPass {
            id: AnalysisPassId::next(),
            kind: AnalysisKind::Embeddings,
            model: EMBEDDING_MODEL.into(),
            model_version: EMBEDDING_MODEL_VERSION.into(),
            completed_at: chrono::Utc::now(),
        },
        Vec::new(),
    );
    sidecar
        .save(&sidecar_path)
        .map_err(|e| anyhow!("save sidecar: {e}"))?;
    Ok(())
}

/// 4×4×4 RGB histogram over raw RGB24 bytes, L1-normalized to 64 dims.
fn color_histogram_64(rgb: &[u8]) -> [f32; EMBEDDING_DIM] {
    let mut hist = [0.0f32; EMBEDDING_DIM];
    let mut count = 0u32;
    for px in rgb.chunks_exact(3) {
        let bin = ((px[0] >> 6) as usize) * 16 + ((px[1] >> 6) as usize) * 4 + (px[2] >> 6) as usize;
        hist[bin] += 1.0;
        count += 1;
    }
    if count > 0 {
        for v in &mut hist {
            *v /= count as f32;
        }
    }
    hist
}

/// Load all rows of a `.rookvec` file back as `dim`-sized vectors.
pub fn load_rookvec(path: &Path, dim: usize) -> Result<Vec<Vec<f32>>> {
    let bytes = fs::read(path).context("read .rookvec")?;
    if dim == 0 || bytes.len() % (dim * 4) != 0 {
        return Err(anyhow!(
            ".rookvec size {} not a multiple of dim {dim} * 4",
            bytes.len()
        ));
    }
    Ok(bytes
        .chunks_exact(dim * 4)
        .map(|row| {
            row.chunks_exact(4)
                .map(|b| f32::from_le_bytes([b[0], b[1], b[2], b[3]]))
                .collect()
        })
        .collect())
}

fn execute_prerender_job(kind: PrerenderJobKind) -> Result<()> {
    Err(anyhow!(
        "prerender runner not registered for {}",
        prerender_kind_db_name(kind)
    ))
}

fn push_job(queue: &Arc<Mutex<VecDeque<(String, JobSpec)>>>, id: String, spec: JobSpec) {
    let mut q = queue.lock();
    push_job_locked(&mut q, id, spec);
}

fn push_job_locked(queue: &mut VecDeque<(String, JobSpec)>, id: String, spec: JobSpec) {
    let pos = queue
        .iter()
        .position(|(_, existing)| existing.priority < spec.priority);
    if let Some(pos) = pos {
        queue.insert(pos, (id, spec));
    } else {
        queue.push_back((id, spec));
    }
}

fn analysis_kind_db_name(kind: AnalysisKind) -> &'static str {
    match kind {
        AnalysisKind::SpeechToText => "analysis:speech_to_text",
        AnalysisKind::SceneDetection => "analysis:scene_detection",
        AnalysisKind::ObjectDetection => "analysis:object_detection",
        AnalysisKind::ActionRecognition => "analysis:action_recognition",
        AnalysisKind::FaceClustering => "analysis:face_clustering",
        AnalysisKind::EmotionAnalysis => "analysis:emotion_analysis",
        AnalysisKind::AudioEvents => "analysis:audio_events",
        AnalysisKind::Embeddings => "analysis:embeddings",
    }
}

fn parse_analysis_kind(kind: &str) -> Option<AnalysisKind> {
    match kind {
        "analysis:speech_to_text" | "analysis_speech_to_text" | "speech_to_text" => {
            Some(AnalysisKind::SpeechToText)
        }
        "analysis:scene_detection" | "analysis_scene_detection" | "scene_detection" => {
            Some(AnalysisKind::SceneDetection)
        }
        "analysis:object_detection" | "analysis_object_detection" | "object_detection" => {
            Some(AnalysisKind::ObjectDetection)
        }
        "analysis:action_recognition" | "analysis_action_recognition" | "action_recognition" => {
            Some(AnalysisKind::ActionRecognition)
        }
        "analysis:face_clustering" | "analysis_face_clustering" | "face_clustering" => {
            Some(AnalysisKind::FaceClustering)
        }
        "analysis:emotion_analysis" | "analysis_emotion_analysis" | "emotion_analysis" => {
            Some(AnalysisKind::EmotionAnalysis)
        }
        "analysis:audio_events" | "analysis_audio_events" | "audio_events" => {
            Some(AnalysisKind::AudioEvents)
        }
        "analysis:embeddings" | "analysis_embeddings" | "embeddings" => {
            Some(AnalysisKind::Embeddings)
        }
        _ => None,
    }
}

fn prerender_kind_db_name(kind: PrerenderJobKind) -> &'static str {
    match kind {
        PrerenderJobKind::GenerateBroll => "prerender:generate_broll",
        PrerenderJobKind::InpaintGap => "prerender:inpaint_gap",
        PrerenderJobKind::AudioExtension => "prerender:audio_extension",
        PrerenderJobKind::Stabilize => "prerender:stabilize",
        PrerenderJobKind::ColorCorrect => "prerender:color_correct",
    }
}

fn parse_prerender_kind(kind: &str) -> Option<PrerenderJobKind> {
    match kind {
        "prerender:generate_broll" | "prerender_generate_broll" | "generate_broll" => {
            Some(PrerenderJobKind::GenerateBroll)
        }
        "prerender:inpaint_gap" | "prerender_inpaint_gap" | "inpaint_gap" => {
            Some(PrerenderJobKind::InpaintGap)
        }
        "prerender:audio_extension" | "prerender_audio_extension" | "audio_extension" => {
            Some(PrerenderJobKind::AudioExtension)
        }
        "prerender:stabilize" | "prerender_stabilize" | "stabilize" => {
            Some(PrerenderJobKind::Stabilize)
        }
        "prerender:color_correct" | "prerender_color_correct" | "color_correct" => {
            Some(PrerenderJobKind::ColorCorrect)
        }
        _ => None,
    }
}

fn choose_thumb_dimensions(asset: &AssetRow) -> (u32, u32) {
    let width = asset.width.unwrap_or(1280).max(1) as u32;
    let height = asset.height.unwrap_or(720).max(1) as u32;
    let max_dim = 512u32;
    if width <= max_dim && height <= max_dim {
        (width, height)
    } else {
        let scale = (max_dim as f32 / width as f32).min(max_dim as f32 / height as f32);
        let w = (width as f32 * scale).round().max(1.0) as u32;
        let h = (height as f32 * scale).round().max(1.0) as u32;
        (w, h)
    }
}

fn choose_proxy_dimensions(asset: &AssetRow) -> (u32, u32) {
    let width = asset.width.unwrap_or(1920).max(1) as u32;
    let height = asset.height.unwrap_or(1080).max(1) as u32;
    let target = 960u32;
    if width <= target && height <= target {
        (width, height)
    } else {
        let scale = (target as f32 / width as f32).min(target as f32 / height as f32);
        let w = (width as f32 * scale).round().max(1.0) as u32;
        let h = (height as f32 * scale).round().max(1.0) as u32;
        (w, h)
    }
}

fn choose_capture_time(asset: &AssetRow) -> f64 {
    let fps = match (asset.fps_num, asset.fps_den) {
        (Some(n), Some(d)) if d != 0 => Some(n as f64 / d as f64),
        _ => None,
    };
    if let (Some(frames), Some(fps)) = (asset.duration_frames, fps) {
        if fps > 0.0 {
            return (frames as f64 / fps) * 0.5;
        }
    }
    0.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn analysis_job_kinds_roundtrip_through_db_names() {
        for kind in DEFAULT_ANALYSIS_ORDER {
            let job_kind = JobKind::Analysis(*kind);
            assert_eq!(parse_job_kind(job_kind.db_kind()), Some(job_kind));
        }
    }

    #[test]
    fn prerender_job_kinds_roundtrip_through_db_names() {
        for kind in [
            PrerenderJobKind::GenerateBroll,
            PrerenderJobKind::InpaintGap,
            PrerenderJobKind::AudioExtension,
            PrerenderJobKind::Stabilize,
            PrerenderJobKind::ColorCorrect,
        ] {
            let job_kind = JobKind::Prerender(kind);
            assert_eq!(parse_job_kind(job_kind.db_kind()), Some(job_kind));
        }
    }

    #[test]
    fn priority_queue_orders_higher_priority_first_and_keeps_fifo_for_ties() {
        let mut queue = VecDeque::new();
        push_job_locked(
            &mut queue,
            "low".to_string(),
            JobSpec {
                asset_id: "asset".to_string(),
                kind: JobKind::Waveform,
                priority: 0,
            },
        );
        push_job_locked(
            &mut queue,
            "high".to_string(),
            JobSpec {
                asset_id: "asset".to_string(),
                kind: JobKind::Proxy,
                priority: 10,
            },
        );
        push_job_locked(
            &mut queue,
            "low-2".to_string(),
            JobSpec {
                asset_id: "asset".to_string(),
                kind: JobKind::SeekIndex,
                priority: 0,
            },
        );

        let ids: Vec<_> = queue.into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids, vec!["high", "low", "low-2"]);
    }

    #[test]
    fn analysis_queue_budget_is_never_zero() {
        let (tx_submit, _rx_submit) = unbounded::<(String, JobSpec)>();
        let (tx_cancel, _rx_cancel) = unbounded::<String>();
        let (_tx_events, rx_events) = unbounded::<JobEvent>();
        let handle = JobsHandle {
            tx_submit,
            tx_cancel,
            rx_events,
            db_path: Arc::new(PathBuf::from("/tmp/rook-test.sqlite")),
        };

        let manager = AnalysisQueueManager::new(handle).with_memory_budget_gb(0);
        assert_eq!(manager.memory_budget_gb(), 1);
    }

    #[test]
    fn persisted_analysis_jobs_load_from_project_db() {
        let db_path = std::env::temp_dir().join(format!("rook-jobs-{}.sqlite", Uuid::new_v4()));
        let db = ProjectDb::open_or_create(&db_path).unwrap();
        db.enqueue_job(
            "job-1",
            "asset-1",
            JobKind::Analysis(AnalysisKind::SpeechToText).db_kind(),
            5,
        )
        .unwrap();

        let rows = db.list_pending_jobs().unwrap();
        assert_eq!(rows.len(), 1);
        let spec = job_spec_from_row(&rows[0]).unwrap();
        assert_eq!(spec.asset_id, "asset-1");
        assert_eq!(spec.kind, JobKind::Analysis(AnalysisKind::SpeechToText));
        assert_eq!(spec.priority, 5);

        drop(db);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("sqlite-shm"));
    }

    #[test]
    fn prerender_queue_persists_requests_by_priority() {
        let db_path = std::env::temp_dir().join(format!("rook-jobs-{}.sqlite", Uuid::new_v4()));
        let (tx_submit, _rx_submit) = unbounded::<(String, JobSpec)>();
        let (tx_cancel, _rx_cancel) = unbounded::<String>();
        let (_tx_events, rx_events) = unbounded::<JobEvent>();
        let handle = JobsHandle {
            tx_submit,
            tx_cancel,
            rx_events,
            db_path: Arc::new(db_path.clone()),
        };
        let manager = PrerenderQueueManager::new(handle);
        let requests = vec![
            prerender_request(PrerenderJobKind::ColorCorrect, 0.2),
            prerender_request(PrerenderJobKind::InpaintGap, 0.9),
        ];

        let ids = manager
            .enqueue_requests(&requests, "timeline", 100)
            .expect("enqueue requests");
        assert_eq!(ids.len(), 2);

        let db = ProjectDb::open_or_create(&db_path).unwrap();
        let rows = db.list_pending_jobs().unwrap();
        assert_eq!(rows.len(), 2);
        let first = job_spec_from_row(&rows[0]).unwrap();
        let second = job_spec_from_row(&rows[1]).unwrap();
        assert_eq!(first.kind, JobKind::Prerender(PrerenderJobKind::InpaintGap));
        assert_eq!(
            second.kind,
            JobKind::Prerender(PrerenderJobKind::ColorCorrect)
        );
        assert!(first.priority > second.priority);
        assert_eq!(first.asset_id, "timeline");

        drop(db);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("sqlite-shm"));
    }

    #[test]
    fn semantic_job_feedback_appends_terminal_trace_event() {
        let db_path = std::env::temp_dir().join(format!("rook-jobs-{}.sqlite", Uuid::new_v4()));
        let db = ProjectDb::open_or_create(&db_path).unwrap();
        db.ensure_project("project-1", "Project", None).unwrap();
        db.upsert_project_agent_plan_json(
            "project-1",
            &serde_json::to_value(empty_package()).unwrap(),
        )
        .unwrap();
        drop(db);

        let manager = SemanticJobFeedbackManager::new(db_path.clone(), "project-1");
        let recorded = manager
            .record_event(&JobEvent {
                id: "job-1".to_string(),
                asset_id: "asset-1".to_string(),
                kind: JobKind::Analysis(AnalysisKind::SpeechToText),
                status: JobStatus::Failed("runner missing".to_string()),
            })
            .unwrap();
        assert!(recorded);

        let db = ProjectDb::open_or_create(&db_path).unwrap();
        let plan_json = db
            .get_project_agent_plan_json("project-1")
            .unwrap()
            .expect("semantic plan");
        let package: SemanticPlanPackage = serde_json::from_value(plan_json).unwrap();
        assert_eq!(package.trace.len(), 1);
        assert_eq!(package.trace[0].stage, PlanningTraceStage::JobFeedback);
        assert_eq!(package.trace[0].metadata["job_id"], "job-1");
        assert_eq!(package.trace[0].metadata["status"], "failed");
        assert_eq!(package.trace[0].metadata["error"], "runner missing");

        drop(db);
        cleanup_db(db_path);
    }

    #[test]
    fn semantic_job_feedback_ignores_nonsemantic_or_nonterminal_events() {
        let db_path = std::env::temp_dir().join(format!("rook-jobs-{}.sqlite", Uuid::new_v4()));
        let db = ProjectDb::open_or_create(&db_path).unwrap();
        db.ensure_project("project-1", "Project", None).unwrap();
        db.upsert_project_agent_plan_json(
            "project-1",
            &serde_json::to_value(empty_package()).unwrap(),
        )
        .unwrap();
        drop(db);

        let manager = SemanticJobFeedbackManager::new(db_path.clone(), "project-1");
        assert!(
            !manager
                .record_event(&JobEvent {
                    id: "job-1".to_string(),
                    asset_id: "asset-1".to_string(),
                    kind: JobKind::Waveform,
                    status: JobStatus::Done,
                })
                .unwrap()
        );
        assert!(
            !manager
                .record_event(&JobEvent {
                    id: "job-2".to_string(),
                    asset_id: "asset-1".to_string(),
                    kind: JobKind::Prerender(PrerenderJobKind::GenerateBroll),
                    status: JobStatus::Running,
                })
                .unwrap()
        );

        let db = ProjectDb::open_or_create(&db_path).unwrap();
        let plan_json = db
            .get_project_agent_plan_json("project-1")
            .unwrap()
            .expect("semantic plan");
        let package: SemanticPlanPackage = serde_json::from_value(plan_json).unwrap();
        assert!(package.trace.is_empty());

        drop(db);
        cleanup_db(db_path);
    }

    #[test]
    fn jobs_handle_semantic_feedback_forwards_events_and_records_trace() {
        let db_path = std::env::temp_dir().join(format!("rook-jobs-{}.sqlite", Uuid::new_v4()));
        let db = ProjectDb::open_or_create(&db_path).unwrap();
        db.ensure_project("project-1", "Project", None).unwrap();
        db.upsert_project_agent_plan_json(
            "project-1",
            &serde_json::to_value(empty_package()).unwrap(),
        )
        .unwrap();
        drop(db);

        let (tx_submit, _rx_submit) = unbounded::<(String, JobSpec)>();
        let (tx_cancel, _rx_cancel) = unbounded::<String>();
        let (tx_events, rx_events) = unbounded::<JobEvent>();
        let handle = JobsHandle {
            tx_submit,
            tx_cancel,
            rx_events,
            db_path: Arc::new(db_path.clone()),
        }
        .with_semantic_feedback("project-1");

        tx_events
            .send(JobEvent {
                id: "job-1".to_string(),
                asset_id: "asset-1".to_string(),
                kind: JobKind::Prerender(PrerenderJobKind::InpaintGap),
                status: JobStatus::Done,
            })
            .unwrap();

        let forwarded = handle
            .rx_events
            .recv_timeout(Duration::from_secs(1))
            .expect("forwarded event");
        assert_eq!(forwarded.id, "job-1");
        assert_eq!(forwarded.kind, JobKind::Prerender(PrerenderJobKind::InpaintGap));

        let db = ProjectDb::open_or_create(&db_path).unwrap();
        let plan_json = db
            .get_project_agent_plan_json("project-1")
            .unwrap()
            .expect("semantic plan");
        let package: SemanticPlanPackage = serde_json::from_value(plan_json).unwrap();
        assert_eq!(package.trace.len(), 1);
        assert_eq!(package.trace[0].metadata["job_kind"], "prerender:inpaint_gap");
        assert_eq!(package.trace[0].metadata["status"], "done");

        drop(tx_events);
        drop(handle);
        drop(db);
        cleanup_db(db_path);
    }

    #[test]
    fn scene_detection_writes_shot_sidecar() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            eprintln!("skipping: ffmpeg not available");
            return;
        }

        // Two solid-color 1s halves: hard cut at t=1.0 the scene filter must find.
        let dir = std::env::temp_dir().join(format!("rook-scene-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("clip.mp4");
        let status = std::process::Command::new("ffmpeg")
            .args(["-f", "lavfi", "-i", "color=c=red:s=320x240:d=1:r=30"])
            .args(["-f", "lavfi", "-i", "color=c=blue:s=320x240:d=1:r=30"])
            .args(["-filter_complex", "[0:v][1:v]concat=n=2:v=1[v]"])
            .args(["-map", "[v]", "-pix_fmt", "yuv420p", "-y"])
            .arg(&clip)
            .output()
            .expect("run ffmpeg");
        assert!(status.status.success(), "synthesize test clip");

        let asset = AssetRow {
            id: "asset-scene-1".to_string(),
            project_id: "project-1".to_string(),
            kind: "video".to_string(),
            src_abs: clip.to_string_lossy().into_owned(),
            width: Some(320),
            height: Some(240),
            duration_frames: Some(60),
            fps_num: Some(30),
            fps_den: Some(1),
            audio_channels: None,
            sample_rate: None,
            metadata_json: None,
            proxy_path: None,
            duration_seconds: Some(2.0),
            codec: None,
            bitrate_mbps: None,
            is_proxy_ready: false,
            bit_depth: None,
            is_hdr: false,
            is_variable_framerate: false,
        };

        run_scene_detection(&asset).expect("scene detection");

        let sidecar_path = SemanticSidecar::path_for_proxy(&clip);
        let sidecar = SemanticSidecar::load(&sidecar_path).expect("load sidecar");
        assert_eq!(sidecar.passes.len(), 1);
        assert_eq!(sidecar.passes[0].kind, AnalysisKind::SceneDetection);
        let shots = sidecar.objects_of_kind(SemanticKind::Shot);
        assert_eq!(shots.len(), 2, "expected cut at t=1.0: {shots:?}");
        assert_eq!(shots[0].range.start_frame, 0);
        assert_eq!(shots[0].range.end_frame, shots[1].range.start_frame);
        assert_eq!(shots[1].range.end_frame, 60);
        assert_eq!(shots[0].source_asset_id, semantic_asset_id("asset-scene-1"));

        // Re-run replaces the pass instead of duplicating objects.
        run_scene_detection(&asset).expect("re-run scene detection");
        let sidecar = SemanticSidecar::load(&sidecar_path).unwrap();
        assert_eq!(sidecar.passes.len(), 1);
        assert_eq!(sidecar.objects_of_kind(SemanticKind::Shot).len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn replan_builds_plan_from_sidecars_and_keeps_history() {
        if std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_err()
        {
            eprintln!("skipping: ffmpeg not available");
            return;
        }

        let dir = std::env::temp_dir().join(format!("rook-replan-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("clip.mp4");
        let status = std::process::Command::new("ffmpeg")
            .args(["-f", "lavfi", "-i", "color=c=red:s=320x240:d=1:r=30"])
            .args(["-f", "lavfi", "-i", "color=c=blue:s=320x240:d=1:r=30"])
            .args(["-filter_complex", "[0:v][1:v]concat=n=2:v=1[v]"])
            .args(["-map", "[v]", "-pix_fmt", "yuv420p", "-y"])
            .arg(&clip)
            .output()
            .expect("run ffmpeg");
        assert!(status.status.success(), "synthesize test clip");

        let db_path = dir.join("project.sqlite");
        let db = ProjectDb::open_or_create(&db_path).unwrap();
        db.ensure_project("project-1", "Project", None).unwrap();
        let asset_id = db
            .insert_asset_row(
                "project-1",
                "video",
                &clip,
                None,
                Some(320),
                Some(240),
                Some(60),
                Some(30),
                Some(1),
                None,
                None,
                Some(2.0),
                None,
                None,
                None,
                false,
                false,
                None,
            )
            .unwrap();
        // Pre-existing plan with one override entry that must survive replan.
        let prev = empty_package().with_trace_event(PlanningTraceEvent::new(
            PlanningTraceStage::JobFeedback,
            "earlier job",
        ));
        db.upsert_project_agent_plan_json("project-1", &serde_json::to_value(prev).unwrap())
            .unwrap();
        let asset = db.get_asset(&asset_id).unwrap();
        drop(db);

        // No sidecars yet: replan is a no-op.
        assert!(!replan_project(&db_path, "project-1", SemanticPlanBuildConfig::default()).unwrap());

        run_scene_detection(&asset).expect("scene detection");
        assert!(replan_project(&db_path, "project-1", SemanticPlanBuildConfig::default()).unwrap());

        let db = ProjectDb::open_or_create(&db_path).unwrap();
        let plan_json = db
            .get_project_agent_plan_json("project-1")
            .unwrap()
            .expect("semantic plan");
        let package: SemanticPlanPackage = serde_json::from_value(plan_json).unwrap();
        assert!(
            !package.edit_plan.decisions.is_empty(),
            "shots should rank into decisions"
        );
        assert_eq!(
            package.trace[0].message, "earlier job",
            "previous trace carried forward"
        );
        assert!(
            package
                .trace
                .iter()
                .any(|e| e.message == "re-planned from sidecars"),
            "replan trace appended"
        );

        drop(db);
        let _ = fs::remove_dir_all(&dir);
    }

    fn ffmpeg_available() -> bool {
        std::process::Command::new("ffmpeg")
            .arg("-version")
            .output()
            .is_ok()
    }

    fn test_asset(id: &str, kind: &str, path: &Path, duration_s: f64, frames: i64) -> AssetRow {
        AssetRow {
            id: id.to_string(),
            project_id: "project-1".to_string(),
            kind: kind.to_string(),
            src_abs: path.to_string_lossy().into_owned(),
            width: if kind == "video" { Some(320) } else { None },
            height: if kind == "video" { Some(240) } else { None },
            duration_frames: Some(frames),
            fps_num: Some(30),
            fps_den: Some(1),
            audio_channels: if kind == "audio" { Some(1) } else { None },
            sample_rate: if kind == "audio" { Some(44100) } else { None },
            metadata_json: None,
            proxy_path: None,
            duration_seconds: Some(duration_s),
            codec: None,
            bitrate_mbps: None,
            is_proxy_ready: false,
            bit_depth: None,
            is_hdr: false,
            is_variable_framerate: false,
        }
    }

    #[test]
    fn whisper_transcript_parses_segments_and_drops_blank_text() {
        let json = r#"{
            "transcription": [
                {"offsets": {"from": 0, "to": 2500}, "text": " Hello world."},
                {"offsets": {"from": 2500, "to": 2600}, "text": "   "},
                {"offsets": {"from": 3000, "to": 5000}, "text": " Second line."}
            ]
        }"#;
        let segments = parse_whisper_transcript(json).unwrap();
        assert_eq!(segments.len(), 2);
        assert_eq!(segments[0].start_s, 0.0);
        assert_eq!(segments[0].end_s, 2.5);
        assert_eq!(segments[0].text, "Hello world.");
        assert_eq!(segments[1].start_s, 3.0);

        assert!(parse_whisper_transcript("{}").is_err());
    }

    #[test]
    fn loud_spans_finds_sustained_peaks_above_median() {
        // 0.1s cadence; quiet floor at -30 LUFS with a 0.5s burst at -12.
        let mut samples: Vec<(f64, f64)> = (0..30).map(|i| (i as f64 * 0.1, -30.0)).collect();
        for (_, m) in samples.iter_mut().skip(10).take(6) {
            *m = -12.0;
        }
        let spans = loud_spans(&samples, 10.0, 0.3);
        assert_eq!(spans.len(), 1);
        let (start, end, peak) = spans[0];
        assert!((start - 1.0).abs() < 1e-9);
        assert!((end - 1.5).abs() < 1e-9);
        assert_eq!(peak, -12.0);

        // Burst shorter than min duration is ignored.
        let spans = loud_spans(&samples, 10.0, 0.7);
        assert!(spans.is_empty());
    }

    #[test]
    fn audio_event_detection_finds_silence_gap() {
        if !ffmpeg_available() {
            eprintln!("skipping: ffmpeg not available");
            return;
        }
        let dir = std::env::temp_dir().join(format!("rook-audio-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let wav = dir.join("clip.wav");
        // 1s tone, 1s digital silence, 1s tone.
        let out = std::process::Command::new("ffmpeg")
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=1"])
            .args(["-f", "lavfi", "-i", "anullsrc=r=44100:cl=mono:d=1"])
            .args(["-f", "lavfi", "-i", "sine=frequency=440:duration=1"])
            .args(["-filter_complex", "[0][1][2]concat=n=3:v=0:a=1[a]"])
            .args(["-map", "[a]", "-y"])
            .arg(&wav)
            .output()
            .expect("run ffmpeg");
        assert!(out.status.success(), "synthesize test audio");

        let asset = test_asset("asset-audio-1", "audio", &wav, 3.0, 90);
        run_audio_event_detection(&asset).expect("audio event detection");

        let sidecar_path = SemanticSidecar::path_for_proxy(&wav);
        let sidecar = SemanticSidecar::load(&sidecar_path).expect("load sidecar");
        let events = sidecar.objects_of_kind(SemanticKind::AudioEvent);
        let silences: Vec<_> = events.iter().filter(|o| o.label == "silence").collect();
        assert_eq!(silences.len(), 1, "one silence span: {events:?}");
        let (start_s, end_s) = silences[0].time_s.unwrap();
        assert!(
            (start_s - 1.0).abs() < 0.2,
            "silence starts ~1.0s, got {start_s}"
        );
        assert!((end_s - 2.0).abs() < 0.2, "silence ends ~2.0s, got {end_s}");
        assert_eq!(silences[0].attributes["event_type"], "silence");

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn speech_to_text_without_audio_records_empty_pass() {
        if !ffmpeg_available() {
            eprintln!("skipping: ffmpeg not available");
            return;
        }
        let dir = std::env::temp_dir().join(format!("rook-stt-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("mute.mp4");
        let out = std::process::Command::new("ffmpeg")
            .args(["-f", "lavfi", "-i", "color=c=red:s=160x120:d=1:r=30"])
            .args(["-pix_fmt", "yuv420p", "-y"])
            .arg(&clip)
            .output()
            .expect("run ffmpeg");
        assert!(out.status.success());

        let asset = test_asset("asset-mute-1", "video", &clip, 1.0, 30);
        run_speech_to_text(&asset).expect("no-audio STT is a valid empty pass");

        let sidecar = SemanticSidecar::load(&SemanticSidecar::path_for_proxy(&clip)).unwrap();
        assert_eq!(sidecar.passes.len(), 1);
        assert_eq!(sidecar.passes[0].kind, AnalysisKind::SpeechToText);
        assert!(sidecar.objects_of_kind(SemanticKind::Dialogue).is_empty());

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn embeddings_attach_color_histograms_to_shots() {
        if !ffmpeg_available() {
            eprintln!("skipping: ffmpeg not available");
            return;
        }
        let dir = std::env::temp_dir().join(format!("rook-embed-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("clip.mp4");
        let out = std::process::Command::new("ffmpeg")
            .args(["-f", "lavfi", "-i", "color=c=red:s=320x240:d=1:r=30"])
            .args(["-f", "lavfi", "-i", "color=c=blue:s=320x240:d=1:r=30"])
            .args(["-filter_complex", "[0:v][1:v]concat=n=2:v=1[v]"])
            .args(["-map", "[v]", "-pix_fmt", "yuv420p", "-y"])
            .arg(&clip)
            .output()
            .expect("run ffmpeg");
        assert!(out.status.success());

        let asset = test_asset("asset-embed-1", "video", &clip, 2.0, 60);
        run_scene_detection(&asset).expect("scene detection");
        run_embedding_generation(&asset).expect("embedding generation");

        let sidecar = SemanticSidecar::load(&SemanticSidecar::path_for_proxy(&clip)).unwrap();
        let shots = sidecar.objects_of_kind(SemanticKind::Shot);
        assert_eq!(shots.len(), 2);
        for shot in &shots {
            assert_eq!(shot.embeddings.len(), 1, "shot has one embedding ref");
            assert_eq!(shot.embeddings[0].model, EMBEDDING_MODEL);
            assert_eq!(shot.embeddings[0].dim, EMBEDDING_DIM as u32);
        }

        let vectors = load_rookvec(&rookvec_path(&clip, EMBEDDING_MODEL), EMBEDDING_DIM).unwrap();
        assert_eq!(vectors.len(), 2);
        let red = &vectors[shots[0].embeddings[0].row as usize];
        let blue = &vectors[shots[1].embeddings[0].row as usize];
        // Pure-color shots land in disjoint histogram bins → near-zero cosine.
        let dot: f32 = red.iter().zip(blue.iter()).map(|(a, b)| a * b).sum();
        assert!(dot < 0.1, "red/blue shots should be dissimilar, dot={dot}");
        assert!(red.iter().sum::<f32>() > 0.99, "L1-normalized histogram");

        // Re-run keeps exactly one ref per shot (no duplicates).
        run_embedding_generation(&asset).expect("re-run embeddings");
        let sidecar = SemanticSidecar::load(&SemanticSidecar::path_for_proxy(&clip)).unwrap();
        for shot in sidecar.objects_of_kind(SemanticKind::Shot) {
            assert_eq!(shot.embeddings.len(), 1);
        }

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn classify_emotion_picks_dominant_lexicon_match() {
        assert_eq!(classify_emotion("I am so happy, this is great!"), Some(("joy", 2)));
        assert_eq!(classify_emotion("That was unbelievable. Wow."), Some(("surprise", 2)));
        assert_eq!(classify_emotion("the quarterly report is attached"), None);
        // Punctuation/case insensitive.
        assert_eq!(classify_emotion("SCARED? Terrified!"), Some(("fear", 2)));
    }

    #[test]
    fn motion_spans_classify_and_merge_windows() {
        // 30 fps for 2s: first second static (score 0), second second noisy (0.3).
        let samples: Vec<(f64, f64)> = (0..60)
            .map(|i| {
                let t = i as f64 / 30.0;
                (t, if t < 1.0 { 0.0 } else { 0.3 })
            })
            .collect();
        let spans = motion_spans(&samples, 0.5);
        assert_eq!(spans.len(), 2, "{spans:?}");
        assert_eq!(spans[0].0, "static");
        assert!(spans[0].1 < 0.05 && (spans[0].2 - 1.0).abs() < 0.1);
        assert_eq!(spans[1].0, "high motion");
        assert!((spans[1].1 - 1.0).abs() < 0.1);
    }

    #[test]
    fn action_recognition_separates_static_from_noise() {
        if !ffmpeg_available() {
            eprintln!("skipping: ffmpeg not available");
            return;
        }
        let dir = std::env::temp_dir().join(format!("rook-action-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("clip.mp4");
        // 1s static gray, then 1s strobing black/white (full-frame change
        // every frame — high motion that survives encoding).
        let out = std::process::Command::new("ffmpeg")
            .args(["-f", "lavfi", "-i", "color=c=gray:s=320x240:d=1:r=30"])
            .args([
                "-f", "lavfi", "-i",
                "color=c=white:s=320x240:d=1:r=30,negate=enable='mod(n\\,2)'",
            ])
            .args(["-filter_complex", "[0:v][1:v]concat=n=2:v=1[v]"])
            .args(["-map", "[v]", "-pix_fmt", "yuv420p", "-y"])
            .arg(&clip)
            .output()
            .expect("run ffmpeg");
        assert!(out.status.success(), "synthesize test clip");

        let asset = test_asset("asset-action-1", "video", &clip, 2.0, 60);
        run_action_recognition(&asset).expect("action recognition");

        let sidecar = SemanticSidecar::load(&SemanticSidecar::path_for_proxy(&clip)).unwrap();
        let actions = sidecar.objects_of_kind(SemanticKind::Action);
        assert!(
            actions.iter().any(|o| o.label == "static"),
            "static span found: {actions:?}"
        );
        assert!(
            actions.iter().any(|o| o.label == "high motion"),
            "high-motion span found: {actions:?}"
        );
        // Static span comes first.
        let static_obj = actions.iter().find(|o| o.label == "static").unwrap();
        let motion_obj = actions.iter().find(|o| o.label == "high motion").unwrap();
        assert!(static_obj.range.start_frame < motion_obj.range.start_frame);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn emotion_analysis_tags_dialogue_segments() {
        let dir = std::env::temp_dir().join(format!("rook-emotion-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let clip = dir.join("clip.mp4");
        fs::write(&clip, b"fake media").unwrap();
        let asset = test_asset("asset-emotion-1", "video", &clip, 10.0, 300);

        // Seed sidecar with an STT pass: one joyful line, one neutral line.
        let sidecar_path = SemanticSidecar::path_for_proxy(&clip);
        let mut sidecar =
            SemanticSidecar::new(semantic_asset_id(&asset.id), asset.src_abs.clone());
        let mut joyful = SemanticObject::new(
            SemanticKind::Dialogue,
            semantic_asset_id(&asset.id),
            FrameRange::new(0, 60),
            "I love this, amazing!",
            0.9,
            AnalysisPassId::nil(),
        );
        joyful.attributes = serde_json::json!({"text": "I love this, amazing!"});
        let mut neutral = SemanticObject::new(
            SemanticKind::Dialogue,
            semantic_asset_id(&asset.id),
            FrameRange::new(60, 120),
            "the meeting is at noon",
            0.9,
            AnalysisPassId::nil(),
        );
        neutral.attributes = serde_json::json!({"text": "the meeting is at noon"});
        sidecar.merge_pass(
            AnalysisPass {
                id: AnalysisPassId::next(),
                kind: AnalysisKind::SpeechToText,
                model: "test".into(),
                model_version: "1".into(),
                completed_at: chrono::Utc::now(),
            },
            vec![joyful, neutral],
        );
        sidecar.save(&sidecar_path).unwrap();

        run_emotion_analysis(&asset).expect("emotion analysis");

        let sidecar = SemanticSidecar::load(&sidecar_path).unwrap();
        let emotions = sidecar.objects_of_kind(SemanticKind::Emotion);
        assert_eq!(emotions.len(), 1, "only the joyful line tags: {emotions:?}");
        assert_eq!(emotions[0].label, "joy");
        assert_eq!(emotions[0].range, FrameRange::new(0, 60));
        assert_eq!(emotions[0].attributes["emotion_label"], "joy");
        // Dialogue objects untouched.
        assert_eq!(sidecar.objects_of_kind(SemanticKind::Dialogue).len(), 2);

        let _ = fs::remove_dir_all(&dir);
    }

    /// Real-weights tests need the YOLO model and the bus.jpg fixture.
    fn yolo_fixture() -> Option<PathBuf> {
        let model = models_dir("object_detection").join("yolov8n.onnx");
        let fixture = models_dir("fixtures").join("bus.jpg");
        (model.is_file() && fixture.is_file() && ffmpeg_available()).then_some(fixture)
    }

    fn video_from_image(image: &Path, dir: &Path, seconds: u32) -> PathBuf {
        let clip = dir.join("clip.mp4");
        let out = std::process::Command::new("ffmpeg")
            .args(["-loop", "1"])
            .arg("-i")
            .arg(image)
            .args(["-t", &seconds.to_string(), "-r", "30", "-pix_fmt", "yuv420p", "-y"])
            .arg(&clip)
            .output()
            .expect("run ffmpeg");
        assert!(out.status.success(), "synthesize video from image");
        clip
    }

    #[test]
    fn object_detection_finds_people_and_bus_spans() {
        let Some(fixture) = yolo_fixture() else {
            eprintln!("skipping: yolov8n.onnx / bus.jpg fixture missing");
            return;
        };
        let dir = std::env::temp_dir().join(format!("rook-objdet-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let clip = video_from_image(&fixture, &dir, 3);

        let asset = {
            let mut a = test_asset("asset-objdet-1", "video", &clip, 3.0, 90);
            a.width = Some(810);
            a.height = Some(1080);
            a
        };
        run_object_detection(&asset).expect("object detection");

        let sidecar = SemanticSidecar::load(&SemanticSidecar::path_for_proxy(&clip)).unwrap();
        let objects = sidecar.objects_of_kind(SemanticKind::Object);
        let labels: Vec<&str> = objects.iter().map(|o| o.label.as_str()).collect();
        assert!(labels.contains(&"person"), "person span found: {labels:?}");
        assert!(labels.contains(&"bus"), "bus span found: {labels:?}");
        // Static clip → one contiguous span per class covering ~everything.
        let bus = objects.iter().find(|o| o.label == "bus").unwrap();
        let (start_s, end_s) = bus.time_s.unwrap();
        assert!(start_s < 0.6 && end_s > 2.4, "span covers clip: {start_s}–{end_s}");
        assert!(bus.attributes["bbox"].as_array().unwrap().len() == 4);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn face_clustering_groups_static_people_into_clusters() {
        let Some(fixture) = yolo_fixture() else {
            eprintln!("skipping: yolov8n.onnx / bus.jpg fixture missing");
            return;
        };
        let dir = std::env::temp_dir().join(format!("rook-face-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir).unwrap();
        let clip = video_from_image(&fixture, &dir, 3);

        let asset = {
            let mut a = test_asset("asset-face-1", "video", &clip, 3.0, 90);
            a.width = Some(810);
            a.height = Some(1080);
            a
        };
        run_face_clustering(&asset).expect("face clustering");

        let sidecar = SemanticSidecar::load(&SemanticSidecar::path_for_proxy(&clip)).unwrap();
        let persons = sidecar.objects_of_kind(SemanticKind::Person);
        assert!(!persons.is_empty(), "person clusters found");
        // Identical frames → every appearance of a person re-joins its
        // cluster, so each cluster spans the whole clip in one object.
        for p in &persons {
            assert!(p.attributes["cluster_id"].is_number());
            let (start_s, end_s) = p.time_s.unwrap();
            assert!(end_s > start_s);
        }
        // bus.jpg has multiple visually distinct people → more than one
        // cluster is plausible but not guaranteed; at minimum cluster ids
        // are stable and deduplicated per span.
        let mut seen: Vec<(u64, i64)> = persons
            .iter()
            .map(|p| {
                (
                    p.attributes["cluster_id"].as_u64().unwrap(),
                    p.range.start_frame,
                )
            })
            .collect();
        seen.sort();
        let len_before = seen.len();
        seen.dedup();
        assert_eq!(len_before, seen.len(), "no duplicate cluster spans");

        let _ = fs::remove_dir_all(&dir);
    }

    fn prerender_request(kind: PrerenderJobKind, priority: f32) -> PrerenderRequest {
        PrerenderRequest {
            kind,
            timeline_range: rook_semantic::FrameRange::new(0, 100),
            source_asset_id: None,
            related_objects: Vec::new(),
            priority,
            reason: "test".to_string(),
        }
    }

    fn empty_package() -> SemanticPlanPackage {
        SemanticPlanPackage::new(
            Vec::new(),
            rook_semantic::EditPlan {
                decisions: Vec::new(),
                duration_frames: 0,
            },
            Vec::new(),
            Vec::new(),
        )
    }

    fn cleanup_db(db_path: PathBuf) {
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_file(db_path.with_extension("sqlite-wal"));
        let _ = std::fs::remove_file(db_path.with_extension("sqlite-shm"));
    }
}
