//! "GSC premap": what GSC (dimos's gsc_pgo) needs to relocalize against this map and keep solving it, written into the
//! recording under the map's name (crate::names), like every other map stream:
//!
//! - the keyframes GSC itself makes from one odometry + lidar pair (GSC's own keyframing, `GscPgo::add_key_pose`, fed
//!   as pgo-eval feeds it: each scan with the newest odometry at or before it, both in GSC's body frame), each with its
//!   time, its cloud in the body frame as GSC indexes it, and its solved pose (the corrected tf step 2 wrote);
//! - the pose graph over them: the odometry between consecutive keyframes and the loop closures the Map Editor's own
//!   loop closure (crate::pgo) finds between them at their solved poses, each factor with its information;
//! - GSC's Scan Context descriptor and ring key per keyframe, made by GSC's own crate (dimos-scan-context);
//! - the recording's grouped AprilTag sightings placed in the map, as the LocationConstraints GSC's landmark input
//!   takes (`to_id` = `apriltag/<id>`, the name dimos's AprilTags module gives a marker).
//!
//! The streams and their message types are in docs/schema.md ("GSC premap").
use crate::build::{Cancelled, Progress};
use crate::pgo::{Pgo, PgoConfig};
use crate::tf::{iso, parts, Iso, TfTree};
use anyhow::{bail, Context, Result};
use dimos_recording::lcm::{self, Header, LocationConstraint, Odometry, Pose, PoseStamped};
use dimos_recording::{db, mcap_io, Format, Message, Recording};
use dimos_scan_context::descriptor;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

/// where the descriptor code comes from (the crate is a path dependency until its dimos branch is pushed)
pub const SCAN_CONTEXT_SOURCE: &str = "dimos jeff/feat/gsc_reloc dimos/navigation/scan_context/rust (dimos-scan-context)";

/// The streams, under the map's name: `map/<name>/<leaf>` (`.mcap`), `map_<name>_<leaf>` (`.db`).
pub const KEYFRAMES: &str = "keyframes";
pub const KEYFRAME_POSES: &str = "keyframe_poses";
pub const KEYFRAME_ODOMETRY: &str = "keyframe_odometry";
pub const ODOMETRY_EDGES: &str = "odometry_edges";
pub const LOOP_EDGES: &str = "loop_edges";
pub const SCAN_CONTEXT: &str = "scan_context";
pub const LANDMARKS: &str = "landmarks";
pub const CALIBRATION: &str = "calibration";
pub const LEAVES: [&str; 8] = [KEYFRAMES, KEYFRAME_POSES, KEYFRAME_ODOMETRY, ODOMETRY_EDGES, LOOP_EDGES, SCAN_CONTEXT, LANDMARKS, CALIBRATION];

/// GSC's Scan Context grid (its `scan_context_*` config); a consumer comparing against these must use the same.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct ScanContextOptions {
    pub rings: usize,
    pub sectors: usize,
    /// ring range (m); 0 = from the first keyframe's cloud (`scanReachShare` of its points), as GSC's 0 does
    pub max_range_m: f64,
    pub lidar_height_m: f64,
    pub scan_reach_share: f64,
    pub top_k: usize,
    pub match_threshold: f64,
}

impl Default for ScanContextOptions {
    fn default() -> Self {
        ScanContextOptions { rings: 20, sectors: 60, max_range_m: 0.0, lidar_height_m: 2.0, scan_reach_share: 0.95, top_k: 10, match_threshold: 0.4 }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct PremapOptions {
    /// the lidar GSC reads (its clouds in the odometry's child frame, or a frame tf mounts on it); empty = the tf step's
    pub cloud_stream: String,
    /// the Odometry GSC reads; empty = the one whose child frame is the cloud's frame
    pub odometry_stream: String,
    /// GSC's body frame (its `body_frame`): the odometry and the clouds are moved into it through the static tf
    pub body_frame: String,
    /// GSC's keyframe_min_distance_meters / keyframe_min_rotation_degrees
    pub keyframe_distance_m: f64,
    pub keyframe_rotation_deg: f64,
    /// GSC's auto_aggregate_cloud_size: a due keyframe waits until its gathered scans reach this many voxels (0 = its own scan)
    pub aggregate_points: usize,
    /// GSC's submap_resolution: the voxel the gathered scans are thinned to (m)
    pub voxel_m: f64,
    /// GSC's drop_reseen_points: leave out points the scan before already sent (Go2 L1 re-sends part of each cloud)
    pub drop_reseen_points: bool,
    pub scan_context: ScanContextOptions,
    /// landmark name = prefix + marker id (dimos's AprilTags `landmark_prefix`)
    pub landmark_prefix: String,
    /// per-axis sd of a landmark's position (m), and of its rotation (rad; <= 0 = unknown, a point landmark), as
    /// dimos's AprilTags module states its sightings
    pub tag_position_sd_m: f64,
    pub tag_rotation_sd_rad: f64,
}

impl Default for PremapOptions {
    fn default() -> Self {
        PremapOptions {
            cloud_stream: String::new(),
            odometry_stream: String::new(),
            body_frame: "base_link".into(),
            keyframe_distance_m: 0.5,
            keyframe_rotation_deg: 10.0,
            aggregate_points: 2000,
            voxel_m: 0.1,
            drop_reseen_points: true,
            scan_context: ScanContextOptions::default(),
            landmark_prefix: "apriltag/".into(),
            tag_position_sd_m: 0.05,
            tag_rotation_sd_rad: -1.0,
        }
    }
}

/// GSC's config with the premap step's keyframing options (everything else GSC's defaults); no place recognition.
fn gsc_config(options: &PremapOptions) -> dimos_gsc_pgo::config::Config {
    dimos_gsc_pgo::config::Config {
        keyframe_min_distance_meters: options.keyframe_distance_m,
        keyframe_min_rotation_degrees: options.keyframe_rotation_deg,
        auto_aggregate_cloud_size: options.aggregate_points,
        submap_resolution: options.voxel_m,
        drop_reseen_points: options.drop_reseen_points,
        // only its keyframes are read: no closure candidates, no pressure checks
        closure_sources: dimos_gsc_pgo::config::ClosureSources::InputsOnly,
        pressure_check_frequency: 0,
        ..Default::default()
    }
}

/// An isometry as GSC's row-major rotation and translation.
fn gsc_pose(pose: &Iso) -> ([[f64; 3]; 3], [f64; 3]) {
    let m = pose.rotation.to_rotation_matrix();
    let t = pose.translation.vector;
    (std::array::from_fn(|i| std::array::from_fn(|j| m[(i, j)])), [t.x, t.y, t.z])
}

/// A keyframe of the premap.
#[derive(Debug, Clone)]
pub struct Keyframe {
    pub ts: f64,
    /// the odometry's pose of `frame` (GSC's odometry factor is made from these)
    pub local: Iso,
    /// the solved pose of `frame` in the world frame (the corrected tf)
    pub pose: Iso,
    /// the gathered cloud in `frame`, as GSC indexes and publishes it
    pub cloud: Vec<[f32; 3]>,
    pub descriptor: Vec<f32>,
    pub ring_key: Vec<f32>,
}

/// A pose-graph factor between keyframes `from` and `to`: `to` seen from `from`, with its covariance (6x6 row-major,
/// ROS order x y z rx ry rz, as nav_msgs.Odometry carries it).
#[derive(Debug, Clone)]
pub struct Edge {
    pub from: usize,
    pub to: usize,
    pub relative: Iso,
    pub covariance: [f64; 36],
    pub is_loop: bool,
}

#[derive(Debug, Clone)]
pub struct Premap {
    pub world_frame: String,
    /// the keyframes' frame: GSC's body frame
    pub frame: String,
    pub cloud_stream: String,
    pub odometry_stream: String,
    /// the odometry's fixed frame (keyframe_odometry's frame)
    pub odometry_frame: String,
    pub scans: usize,
    /// keyframes GSC would make that the corrected tf couldn't place (left out)
    pub unplaced: usize,
    /// scans outside the odometry's time span (left out)
    pub outside_odometry: usize,
    pub max_range_m: f64,
    pub keyframes: Vec<Keyframe>,
    pub edges: Vec<Edge>,
    pub landmarks: Vec<LocationConstraint>,
    /// GSC's ranked costs of the premap's own right and wrong fits (its relocalization confidence; GSC never makes them)
    pub calibration: Option<dimos_gsc_pgo::relocalization::calibration::Calibration>,
}

/// Scans read to tell their header clock from their log clock (as the tf step does)
const CLOCK_SAMPLES: usize = 200;

/// The dimos stack's deskewed scans (dimSLAM's `deskewed_cloud`, each in its lidar's frame at the scan's end).
pub const STACK_DESKEWED: &str = "deskewed_cloud";

/// The scans and odometry the premap is built from.
#[derive(Debug, Clone, PartialEq)]
pub struct Source {
    pub cloud_stream: String,
    /// empty: the Odometry whose child is the scans' frame, else the body frame (`odometry_for`)
    pub odometry_stream: String,
    /// which of the paths below, for the record and the log
    pub note: String,
}

/// Where the premap's scans come from, best first: the ones named (cloudStream); dimSLAM's deskewed scans and its
/// odometry (the dimos stack's `deskewed_cloud`, or the Map Editor's own `/dimslam_lidar` + `/dimslam_odometry`); else
/// `raw`, the tf step's scans. Err(raw stream): its points carry their own times and `can_deskew` (an IMU beside it),
/// so dimSLAM should deskew it first (`dimslam::deskew_inputs`), whatever odometry the recording has.
pub fn pick_source(recording: &Recording, options: &PremapOptions, raw: &str, can_deskew: bool) -> Result<std::result::Result<Source, String>> {
    if !options.cloud_stream.is_empty() {
        return Ok(Ok(Source { cloud_stream: options.cloud_stream.clone(), odometry_stream: options.odometry_stream.clone(), note: format!("{} as named (cloudStream), each scan at the odometry interpolated to its stamp", options.cloud_stream) }));
    }
    let streams = recording.streams()?;
    let present = |name: &str| streams.iter().find(|s| s.name.trim_start_matches('/') == name.trim_start_matches('/') && s.count > 0).map(|s| s.name.clone());
    if let Some(stack) = present(STACK_DESKEWED) {
        return Ok(Ok(Source { cloud_stream: stack.clone(), odometry_stream: options.odometry_stream.clone(), note: format!("dimSLAM's deskewed scans from the dimos stack ({stack}) and its odometry") }));
    }
    if let (Some(cloud), Some(odometry)) = (present(crate::dimslam::CLOUD_TOPIC), present(crate::dimslam::ODOMETRY_TOPIC)) {
        return Ok(Ok(Source { cloud_stream: cloud.clone(), odometry_stream: odometry.clone(), note: format!("the Map Editor's dimSLAM: its deskewed scans ({cloud}) and its odometry ({odometry})") }));
    }
    let point_times = crate::dimslam::has_point_times(recording, raw).unwrap_or(false);
    if point_times && can_deskew {
        return Ok(Err(raw.to_string()));
    }
    let why = if point_times { "no IMU to run dimSLAM with" } else { "its points carry no times" };
    Ok(Ok(Source { cloud_stream: raw.to_string(), odometry_stream: options.odometry_stream.clone(), note: format!("{raw} as recorded, not deskewed ({why}): each scan at the odometry interpolated to its stamp") }))
}

/// The pose at `t` along `trajectory` (sorted by time), interpolated between the samples either side; None outside it.
pub fn interpolated(trajectory: &[(f64, Iso)], t: f64) -> Option<Iso> {
    let after = trajectory.partition_point(|(at, _)| *at < t);
    match (after.checked_sub(1).map(|i| &trajectory[i]), trajectory.get(after)) {
        (_, Some((at, pose))) if *at == t => Some(*pose),
        (Some((a, from)), Some((b, to))) => Some(crate::tf::interpolate(from, to, (t - a) / (b - a))),
        _ => None,
    }
}

/// The Odometry stream whose child frame is `frame` (the GSC pair of a lidar), preferring one that isn't a corrected copy.
pub fn odometry_for(recording: &Recording, frame: &str) -> Result<Option<String>> {
    let mut found = Vec::new();
    for stream in recording.streams()?.iter().filter(|s| s.kind == dimos_recording::Kind::Odometry && s.count > 0) {
        let mut child = None;
        recording.for_each(&stream.name, |_, message, _| {
            if let Message::Odometry(odometry) = message {
                child = Some(odometry.child_frame_id.trim_start_matches('/').to_string());
            }
            Ok(false)
        })?;
        if child.as_deref() == Some(frame) {
            found.push(stream.name.clone());
        }
    }
    found.sort_by_key(|name| name.ends_with("_corrected"));
    Ok(found.into_iter().next())
}

/// The one Odometry stream that names no child frame (the M20 vendor's /slam_odom), when there's exactly one.
fn unnamed_odometry(recording: &Recording) -> Result<Option<String>> {
    let mut found = Vec::new();
    for stream in recording.streams()?.iter().filter(|s| s.kind == dimos_recording::Kind::Odometry && s.count > 0 && !s.name.ends_with("_corrected")) {
        let mut child = None;
        recording.for_each(&stream.name, |_, message, _| {
            if let Message::Odometry(odometry) = message {
                child = Some(odometry.child_frame_id.trim_start_matches('/').to_string());
            }
            Ok(false)
        })?;
        if child.as_deref() == Some("") {
            found.push(stream.name.clone());
        }
    }
    Ok(if found.len() == 1 { found.pop() } else { None })
}

/// GSC's keyframes over `options`' lidar + odometry, placed by `tree` in `world_frame` (the corrected tf), with their
/// pose graph (loop closures found by `pgo`'s loop search at the placed poses), descriptors and the landmarks.
pub fn compute(recording: &Recording, tree: &TfTree, world_frame: &str, map: &str, options: &PremapOptions, pgo: &PgoConfig, tf_tolerance: f64, progress: &mut dyn FnMut(Progress), cancel: &AtomicBool) -> Result<Premap> {
    let cloud_stream = options.cloud_stream.clone();
    let mut cloud_frame = String::new();
    recording.for_each(&cloud_stream, |_, message, _| {
        if let Message::Cloud(cloud) = message {
            cloud_frame = cloud.frame_id.trim_start_matches('/').to_string();
        }
        Ok(false)
    })?;
    if cloud_frame.is_empty() {
        bail!("no point cloud in {cloud_stream}");
    }
    let body_frame = options.body_frame.trim_start_matches('/');
    let odometry_stream = if options.odometry_stream.is_empty() {
        // the lidar's own odometry, else the body's (a stream of two lidars, e.g. the M20's, has only the body's)
        let found = match odometry_for(recording, &cloud_frame)? {
            Some(found) => Some(found),
            None => match odometry_for(recording, body_frame)? {
                Some(found) => Some(found),
                None => unnamed_odometry(recording)?,
            },
        };
        found.with_context(|| format!("no Odometry stream has {cloud_frame} ({cloud_stream}'s frame) or the body frame {body_frame} as its child: name the odometry GSC reads (odometryStream)"))?
    } else {
        options.odometry_stream.clone()
    };
    let mut trajectory: Vec<(f64, Iso)> = Vec::new();
    let mut odometry_clock: Vec<(f64, f64)> = Vec::new();
    let (mut child, mut odometry_frame) = (String::new(), String::new());
    // on the header stamps (the clock tf places by), the log time only for an unstamped message; headers on another
    // clock than the log's (Point-LIO's seconds since boot) are moved onto it (clock::onto_log_clock)
    recording.for_each(&odometry_stream, |ts, message, _| {
        if let Message::Odometry(odometry) = message {
            child = odometry.child_frame_id.trim_start_matches('/').to_string();
            odometry_frame = odometry.header.frame_id.trim_start_matches('/').to_string();
            let stamp = odometry.header.ts();
            odometry_clock.push((ts, stamp));
            trajectory.push((if stamp > 0.0 { stamp } else { ts }, iso(odometry.pose.position, odometry.pose.orientation)));
        }
        Ok(true)
    })?;
    if trajectory.is_empty() {
        bail!("{odometry_stream} has no Odometry");
    }
    let odometry_shift = crate::clock::onto_log_clock(&odometry_stream, &odometry_clock)?;
    if odometry_shift != 0.0 {
        for ((_, stamp), (t, _)) in odometry_clock.iter().zip(trajectory.iter_mut()) {
            if *stamp > 0.0 {
                *t += odometry_shift;
            }
        }
        eprintln!("map builder: {odometry_stream}'s header stamps are {odometry_shift:+.3} s off its log clock: moved onto it");
    }
    let mut cloud_clock: Vec<(f64, f64)> = Vec::new();
    recording.for_each(&cloud_stream, |ts, message, _| {
        if let Message::Cloud(cloud) = message {
            cloud_clock.push((ts, cloud.ts));
        }
        Ok(cloud_clock.len() < CLOCK_SAMPLES)
    })?;
    let cloud_shift = crate::clock::onto_log_clock(&cloud_stream, &cloud_clock)?;
    if cloud_shift != 0.0 {
        eprintln!("map builder: {cloud_stream}'s header stamps are {cloud_shift:+.3} s off its log clock: moved onto it");
    }
    trajectory.sort_by(|a, b| a.0.total_cmp(&b.0));
    // GSC's body frame, as pgo-eval poses it: the odometry's child pose times the static mount child -> body, and each
    // cloud moved into it through the static mount from its own frame
    let frame = options.body_frame.trim_start_matches('/').to_string();
    let start = trajectory[0].0;
    // an odometry that names no child (the M20 vendor's) moves the body the scans' frame is mounted on
    if child.is_empty() {
        child = crate::dimslam::static_root(tree, &cloud_frame);
    }
    let body_in_child = tree.lookup(&child, &frame, start, f64::INFINITY).with_context(|| format!("tf has no mount between {child} ({odometry_stream}'s child) and the body frame {frame}"))?;
    for (_, pose) in trajectory.iter_mut() {
        *pose *= body_in_child;
    }
    // each scan's own frame -> body mount, looked up once per frame (a stream can mix lidars, e.g. the M20's front + rear)
    let mut mounts: BTreeMap<String, (Iso, [[f64; 3]; 3], [f64; 3])> = BTreeMap::new();

    let total = recording.streams()?.iter().find(|s| s.name == cloud_stream).map_or(0, |s| s.count);
    let mut gsc = dimos_gsc_pgo::gsc_pgo::GscPgo::new(gsc_config(options));
    let mut made: Vec<(f64, Iso, Vec<[f32; 3]>)> = Vec::new();
    let mut scans = 0usize;
    let mut outside = 0usize;
    recording.for_each(&cloud_stream, |ts, message, _| {
        scans += 1;
        if scans % 32 == 0 {
            progress(Progress { overall: None, stage: "GSC premap: keyframes".into(), stage_index: 0, stage_count: 3, done: scans as u64, total, note: format!("{} keyframes", made.len()) });
            if cancel.load(Ordering::Relaxed) {
                return Err(anyhow::anyhow!(Cancelled));
            }
        }
        let Message::Cloud(cloud) = message else { return Ok(true) };
        // the odometry interpolated to the scan's stamp (its time is the keyframe's): a deskewed scan's stamp is its
        // end, where its points are; a raw one's is its sweep's (stamped) time
        let odometry_ts = if cloud.ts > 0.0 { cloud.ts + cloud_shift } else { ts };
        let Some(local) = interpolated(&trajectory, odometry_ts) else {
            outside += 1;
            return Ok(true);
        };
        let scan_frame = cloud.frame_id.trim_start_matches('/');
        if !mounts.contains_key(scan_frame) {
            let cloud_in_body = tree.lookup(&frame, scan_frame, start, f64::INFINITY).with_context(|| format!("{cloud_stream} has scans in {scan_frame} and tf has no mount from it to the body frame {frame}"))?;
            let (rotation, translation) = gsc_pose(&cloud_in_body);
            mounts.insert(scan_frame.to_string(), (cloud_in_body, rotation, translation));
        }
        let (cloud_in_body, cloud_rotation, cloud_translation) = &mounts[scan_frame];
        let points = if *cloud_in_body == Iso::identity() {
            cloud.points
        } else {
            dimos_gsc_pgo::pointcloud::transform_cloud(&cloud.points, cloud_rotation, cloud_translation)
        };
        let (rotation, translation) = gsc_pose(&local);
        let mut pose = dimos_gsc_pgo::gsc_pgo::PoseWithTime::new(rotation, translation);
        let seconds = odometry_ts as i32;
        pose.set_time(seconds, ((odometry_ts - seconds as f64) * 1e9) as u32);
        let scan = dimos_gsc_pgo::gsc_pgo::CloudWithPose { cloud: Some(std::sync::Arc::new(points)), pose };
        if gsc.add_key_pose(&scan) {
            let time = gsc.key_poses().last().map_or(odometry_ts, |k| k.time);
            let body = gsc.newest_keyframe_cloud().map_or_else(Vec::new, |c| c.to_vec());
            made.push((time, local, body));
        }
        Ok(true)
    })?;
    if scans > 0 && outside == scans {
        let (first, last) = (trajectory[0].0, trajectory[trajectory.len() - 1].0);
        bail!("none of {cloud_stream}'s {scans} scans falls inside {odometry_stream}'s time span ({first:.1} .. {last:.1} s): their clocks don't match, and no constant shift onto the log clock lines them up");
    }

    // the solved pose of each, from the corrected tf
    let mut placed = Vec::new();
    for (ts, local, cloud) in made.iter() {
        if let Some(pose) = tree.lookup(world_frame, &frame, *ts, tf_tolerance) {
            placed.push((*ts, *local, pose, cloud));
        }
    }
    let unplaced = made.len() - placed.len();
    if placed.is_empty() {
        let span = |t: &[(f64, Iso, Vec<[f32; 3]>)]| t.first().zip(t.last()).map_or(String::new(), |(a, b)| format!(" (keyframes {:.1} .. {:.1} s)", a.0, b.0));
        bail!("{cloud_stream} made {} keyframes{} and the tf places none of {frame} in {world_frame} at their times: is the corrected tf on the same clock?", made.len(), span(&made));
    }

    // GSC's descriptor: the ring range set once from the first keyframe's cloud when not given (ScanContextIndex::add_keyframe)
    let sc = &options.scan_context;
    let max_range_m = if sc.max_range_m > 0.0 { sc.max_range_m } else { descriptor::auto_max_range(placed[0].3, sc.scan_reach_share) };
    let descriptor_config = descriptor::Config { n_rings: sc.rings, n_sectors: sc.sectors, max_range_m, candidate_top_k: sc.top_k, match_threshold: sc.match_threshold, lidar_height_m: sc.lidar_height_m };

    // the pose graph: odometry factors and loop closures at the solved poses
    let mut graph = Pgo::new(pgo.clone());
    let mut keyframes = Vec::with_capacity(placed.len());
    for (k, (ts, local, pose, cloud)) in placed.into_iter().enumerate() {
        if k % 16 == 0 {
            progress(Progress { overall: None, stage: "GSC premap: pose graph and scan context".into(), stage_index: 1, stage_count: 3, done: k as u64, total: keyframes.capacity() as u64, note: format!("{} loops", graph.loops.len()) });
            if cancel.load(Ordering::Relaxed) {
                return Err(anyhow::anyhow!(Cancelled));
            }
        }
        graph.add_placed(ts, local, pose, cloud);
        let made = if max_range_m > 0.0 { descriptor::make_descriptor(cloud, &descriptor_config) } else { descriptor::Descriptor::empty() };
        let ring_key = descriptor::make_ring_key(&made);
        keyframes.push(Keyframe { ts, local, pose, cloud: cloud.clone(), descriptor: made.data, ring_key });
    }
    let edges = graph
        .edges()
        .into_iter()
        .map(|e| {
            // information [rx ry rz x y z] -> covariance in ROS order [x y z rx ry rz]
            let [rx, ry, rz, x, y, z] = e.information;
            let mut covariance = [0.0; 36];
            for (axis, information) in [x, y, z, rx, ry, rz].into_iter().enumerate() {
                covariance[axis * 7] = 1.0 / information;
            }
            // the saved shape is the graph's zero-cost point: each edge is the solved poses' own relative pose (the
            // odometry step or ICP fit only chose which keyframes are linked and how stiffly), so only new evidence bends it
            let relative = keyframes[e.from].pose.inverse() * keyframes[e.to].pose;
            Edge { from: e.from, to: e.to, relative, covariance, is_loop: e.is_loop }
        })
        .collect();

    let landmarks = landmarks(recording, tree, world_frame, map, options, tf_tolerance)?;
    progress(Progress { overall: None, stage: "GSC premap: calibration (its own right and wrong fits)".into(), stage_index: 2, stage_count: 3, done: 0, total: 1, note: format!("{} keyframes", keyframes.len()) });
    let started = std::time::Instant::now();
    let calibration = calibration(&keyframes, options, max_range_m);
    if let Some(c) = &calibration {
        eprintln!("map builder: GSC premap {} ({:.1} s)", c.describe(accept_bar(options)), started.elapsed().as_secs_f64());
    }
    Ok(Premap { world_frame: world_frame.to_string(), frame, cloud_stream, odometry_stream, odometry_frame, scans, unplaced, outside_odometry: outside, max_range_m, keyframes, edges, landmarks, calibration })
}

/// GSC's calibration for a premap already in the recording at `path` (its keyframes at their solved poses), written
/// beside it as the premap step writes it: for a premap made before the step did.
pub fn calibrate_existing(path: &Path, map: &str, options: &PremapOptions, generation: f64) -> Result<dimos_gsc_pgo::relocalization::calibration::Calibration> {
    let recording = Recording::open(path)?;
    let format = recording.format();
    let mut poses: Vec<(f64, Iso)> = Vec::new();
    recording.for_each(&crate::names::stream(format, map, KEYFRAME_POSES), |ts, message, _| {
        if let Message::PoseStamped(p) = message {
            poses.push((ts, iso(p.pose.position, p.pose.orientation)));
        }
        Ok(true)
    })?;
    let mut local: Vec<Iso> = Vec::new();
    recording.for_each(&crate::names::stream(format, map, KEYFRAME_ODOMETRY), |_, message, _| {
        if let Message::PoseStamped(p) = message {
            local.push(iso(p.pose.position, p.pose.orientation));
        }
        Ok(true)
    })?;
    // the descriptors' settings, as the step wrote them
    let mut scan_context: Option<serde_json::Value> = None;
    recording.for_each_payload_of(&[&crate::names::stream(format, map, SCAN_CONTEXT)], None, |_, _, _, payload| {
        scan_context = lcm::decode_string(payload).ok().and_then(|text| serde_json::from_str(&text).ok());
        Ok(scan_context.is_none())
    })?;
    let scan_context = scan_context.with_context(|| format!("{} has no {map} scan_context: run the GSC premap step", path.display()))?;
    let number = |key: &str| scan_context[key].as_f64().with_context(|| format!("scan_context has no {key}"));
    let mut options = options.clone();
    options.scan_context = ScanContextOptions {
        rings: number("rings")? as usize,
        sectors: number("sectors")? as usize,
        max_range_m: number("max_range_m")?,
        lidar_height_m: number("lidar_height_m")?,
        scan_reach_share: number("scan_reach_share")?,
        top_k: number("top_k")? as usize,
        match_threshold: number("match_threshold")?,
    };
    let mut clouds: BTreeMap<usize, Vec<[f32; 3]>> = BTreeMap::new();
    recording.for_each(&crate::names::stream(format, map, KEYFRAMES), |_, message, _| {
        if let Message::Cloud(cloud) = message {
            if let Some(k) = cloud.frame_id.strip_prefix("keyframe/").and_then(|k| k.parse().ok()) {
                clouds.insert(k, cloud.points);
            }
        }
        Ok(true)
    })?;
    drop(recording);
    if poses.is_empty() || clouds.len() != poses.len() {
        bail!("{} has {} keyframe poses and {} keyframe clouds for map {map}: run the GSC premap step", path.display(), poses.len(), clouds.len());
    }
    let keyframes: Vec<Keyframe> = poses
        .iter()
        .enumerate()
        .map(|(k, (ts, pose))| Keyframe { ts: *ts, local: local.get(k).copied().unwrap_or(*pose), pose: *pose, cloud: clouds.remove(&k).unwrap_or_default(), descriptor: Vec::new(), ring_key: Vec::new() })
        .collect();
    let calibration = calibration(&keyframes, &options, options.scan_context.max_range_m).with_context(|| format!("map {map}'s keyframes have no clouds to calibrate"))?;
    let row = db::NewRow { ts: poses[poses.len() - 1].0, pose: None, tags: None, payload: lcm::encode_string(&calibration.to_json()) };
    let name = crate::names::stream(format, map, CALIBRATION);
    match format {
        Format::Db => db::write_rows(&mut db::Connection::open(path)?, &name, lcm::STRING_TYPE, &[row])?,
        Format::Mcap => mcap_io::append_generated(path, &[mcap_io::GeneratedChannel::lcm(&name, lcm::STRING_TYPE, generation, vec![(row.ts, row.payload)])])?,
    }
    Ok(calibration)
}

/// GSC's accept bar for a placement (its relocalization_accept_probability at GSC's settings for this premap).
pub fn accept_bar(options: &PremapOptions) -> f64 {
    gsc_config(options).relocalization_accept_probability()
}

/// GSC's calibration of the keyframes (`dimos_gsc_pgo::relocalization::calibration`), at GSC's settings for this premap,
/// each keyframe's candidates ranked by GSC's scan context over the place-recognition clouds GSC makes of the premap
/// (`max_range_m` the descriptors' ring range).
fn calibration(keyframes: &[Keyframe], options: &PremapOptions, max_range_m: f64) -> Option<dimos_gsc_pgo::relocalization::calibration::Calibration> {
    use dimos_gsc_pgo::relocalization::premap as gsc;
    let premap = gsc::Premap {
        keyframes: keyframes
            .iter()
            .map(|k| {
                let (rotation, position) = gsc_pose(&k.pose);
                gsc::PremapKeyframe { time: k.ts, rotation, position, cloud: Some(std::sync::Arc::new(k.cloud.clone())), odometry: Some(gsc_pose(&k.local)) }
            })
            .collect(),
        ..Default::default()
    };
    let config = gsc_config(options);
    let sc = &options.scan_context;
    let descriptor_config = descriptor::Config { n_rings: sc.rings, n_sectors: sc.sectors, max_range_m, candidate_top_k: sc.top_k, match_threshold: sc.match_threshold, lidar_height_m: sc.lidar_height_m };
    let descriptors: Vec<descriptor::Descriptor> = premap
        .place_recognition_clouds(config.target_half_range(1), config.submap_resolution)
        .iter()
        .map(|cloud| cloud.as_ref().map_or_else(descriptor::Descriptor::empty, |c| descriptor::make_descriptor(c, &descriptor_config)))
        .collect();
    let ring_keys: Vec<descriptor::RingKey> = descriptors.iter().map(descriptor::make_ring_key).collect();
    let span = 2 * config.target_half_range(1) + 1;
    // as the live module proposes: ring-key top k outside the keyframe's own span, then the full descriptor under the threshold
    let rank = |k: usize| -> Vec<(usize, f64)> {
        if descriptors[k].is_empty() {
            return Vec::new();
        }
        let others: Vec<usize> = (0..descriptors.len()).filter(|&j| j.abs_diff(k) > span && !descriptors[j].is_empty()).collect();
        let keys: Vec<descriptor::RingKey> = others.iter().map(|&j| ring_keys[j].clone()).collect();
        let mut ranked = descriptor::ring_key_distances(&ring_keys[k], &keys);
        descriptor::order_closest(&mut ranked, 0, sc.top_k);
        ranked
            .iter()
            .take(sc.top_k)
            .filter_map(|&(_, i)| {
                let (distance, shift) = descriptor::best_distance(&descriptors[k], &descriptors[others[i]]);
                ((distance as f64) < sc.match_threshold).then(|| (others[i], descriptor::yaw_from_shift(shift, sc.sectors)))
            })
            .collect()
    };
    dimos_gsc_pgo::relocalization::calibration::compute(&premap, &config, &rank)
}

/// Each grouped AprilTag sighting (`april_tags`) placed in the world frame through the corrected tf at its time.
fn landmarks(recording: &Recording, tree: &TfTree, world_frame: &str, map: &str, options: &PremapOptions, tf_tolerance: f64) -> Result<Vec<LocationConstraint>> {
    let Some((detections, camera_frame)) = crate::tags::read(recording, crate::tags::GROUPED_STREAM)? else { return Ok(Vec::new()) };
    let rotation_variance = if options.tag_rotation_sd_rad > 0.0 { options.tag_rotation_sd_rad.powi(2) } else { -1.0 };
    let position_variance = options.tag_position_sd_m.powi(2);
    let mut covariance = [0.0; 36];
    for (axis, variance) in [rotation_variance, rotation_variance, rotation_variance, position_variance, position_variance, position_variance].into_iter().enumerate() {
        covariance[axis * 7] = variance;
    }
    let mut found = Vec::new();
    for (k, detection) in detections.iter().enumerate() {
        let Some(camera) = tree.lookup(world_frame, &camera_frame, detection.ts, tf_tolerance) else { continue };
        let t = detection.t_cam_marker;
        let (position, orientation) = parts(&(camera * iso([t[0], t[1], t[2]], [t[3], t[4], t[5], t[6]])));
        let to_id = format!("{}{}", options.landmark_prefix, detection.marker_id);
        found.push(LocationConstraint {
            ts: detection.ts,
            constraint_instance_id: format!("{to_id}#{map}/{k}"),
            to_id,
            frame_id: world_frame.to_string(),
            pose: Pose { position, orientation },
            covariance,
            map_id: map.to_string(),
            kind: "apriltag".into(),
        });
    }
    Ok(found)
}

fn pose_of(value: &Iso) -> Pose {
    let (position, orientation) = parts(value);
    Pose { position, orientation }
}

fn row_pose(value: &Iso) -> [f64; 7] {
    let (p, q) = parts(value);
    [p[0], p[1], p[2], q[0], q[1], q[2], q[3]]
}

/// A keyframe's frame name in the graph (as dimos's go2 premap names them).
pub fn keyframe_frame(index: usize) -> String {
    format!("keyframe/{index}")
}

/// One stream to write: its leaf, dimos type, rows (a `.db` keeps poses and tags) and its `.mcap` channel metadata.
struct Written {
    leaf: &'static str,
    kind: &'static str,
    rows: Vec<db::NewRow>,
}

fn streams(premap: &Premap, options: &PremapOptions) -> Vec<Written> {
    let keyframes = premap
        .keyframes
        .iter()
        .enumerate()
        .map(|(k, keyframe)| db::NewRow {
            ts: keyframe.ts,
            pose: Some(row_pose(&keyframe.pose)),
            tags: Some(serde_json::json!({ "keyframe": k, "frame": premap.frame, "world_frame": premap.world_frame })),
            payload: lcm::encode_xyz_cloud(&Header::at(keyframe.ts, &keyframe_frame(k)), &keyframe.cloud, None),
        })
        .collect();
    let poses = premap
        .keyframes
        .iter()
        .enumerate()
        .map(|(k, keyframe)| db::NewRow {
            ts: keyframe.ts,
            pose: Some(row_pose(&keyframe.pose)),
            tags: Some(serde_json::json!({ "keyframe": k })),
            payload: lcm::encode_pose_stamped(&PoseStamped { header: Header::at(keyframe.ts, &premap.world_frame), pose: pose_of(&keyframe.pose) }),
        })
        .collect();
    // each keyframe's odometry pose (what GSC's live side aggregates and keyframes by): GSC aggregates a premap's
    // place-recognition clouds with these, as its live side does, so a clock offset between the odometry and the
    // corrected tf can't smear them
    let odometry = premap
        .keyframes
        .iter()
        .enumerate()
        .map(|(k, keyframe)| db::NewRow {
            ts: keyframe.ts,
            pose: Some(row_pose(&keyframe.local)),
            tags: Some(serde_json::json!({ "keyframe": k })),
            payload: lcm::encode_pose_stamped(&PoseStamped { header: Header::at(keyframe.ts, &premap.odometry_frame), pose: pose_of(&keyframe.local) }),
        })
        .collect();
    let edges = |loops: bool| {
        premap
            .edges
            .iter()
            .filter(|e| e.is_loop == loops)
            .map(|e| {
                let ts = premap.keyframes[e.to].ts;
                let odometry = Odometry { header: Header::at(ts, &keyframe_frame(e.from)), child_frame_id: keyframe_frame(e.to), pose: pose_of(&e.relative) };
                db::NewRow { ts, pose: None, tags: Some(serde_json::json!({ "from": e.from, "to": e.to })), payload: lcm::encode_odometry_with_covariance(&odometry, &e.covariance) }
            })
            .collect::<Vec<_>>()
    };
    let sc = &options.scan_context;
    let scan_context = premap
        .keyframes
        .iter()
        .enumerate()
        .map(|(k, keyframe)| {
            let value = serde_json::json!({
                "keyframe": k,
                "ts": keyframe.ts,
                "ring_key": keyframe.ring_key,
                "descriptor": keyframe.descriptor,
                "rings": sc.rings,
                "sectors": sc.sectors,
                "max_range_m": premap.max_range_m,
                "lidar_height_m": sc.lidar_height_m,
                "top_k": sc.top_k,
                "match_threshold": sc.match_threshold,
                "scan_reach_share": sc.scan_reach_share,
                "frame": premap.frame,
            });
            db::NewRow { ts: keyframe.ts, pose: None, tags: Some(serde_json::json!({ "keyframe": k })), payload: lcm::encode_string(&value.to_string()) }
        })
        .collect();
    let landmarks = premap
        .landmarks
        .iter()
        .map(|l| {
            let pose = iso(l.pose.position, l.pose.orientation);
            db::NewRow { ts: l.ts, pose: Some(row_pose(&pose)), tags: Some(serde_json::json!({ "to_id": l.to_id })), payload: lcm::encode_location_constraint(l) }
        })
        .collect();
    let calibration = premap
        .calibration
        .iter()
        .map(|c| db::NewRow { ts: premap.keyframes.last().map_or(0.0, |k| k.ts), pose: None, tags: None, payload: lcm::encode_string(&c.to_json()) })
        .collect();
    vec![
        Written { leaf: KEYFRAMES, kind: lcm::POINT_CLOUD2_TYPE, rows: keyframes },
        Written { leaf: KEYFRAME_POSES, kind: lcm::POSE_STAMPED_TYPE, rows: poses },
        Written { leaf: KEYFRAME_ODOMETRY, kind: lcm::POSE_STAMPED_TYPE, rows: odometry },
        Written { leaf: ODOMETRY_EDGES, kind: lcm::ODOMETRY_TYPE, rows: edges(false) },
        Written { leaf: LOOP_EDGES, kind: lcm::ODOMETRY_TYPE, rows: edges(true) },
        Written { leaf: SCAN_CONTEXT, kind: lcm::STRING_TYPE, rows: scan_context },
        Written { leaf: LANDMARKS, kind: lcm::LOCATION_CONSTRAINT_TYPE, rows: landmarks },
        Written { leaf: CALIBRATION, kind: lcm::STRING_TYPE, rows: calibration },
    ]
}

/// Writes the premap's streams into the recording at `path` under map `map` (each replaced; an empty one removed).
pub fn write(path: &Path, map: &str, premap: &Premap, options: &PremapOptions, generation: f64) -> Result<BTreeMap<String, usize>> {
    let format = dimos_recording::format_of(path)?;
    let written = streams(premap, options);
    let mut counts = BTreeMap::new();
    match format {
        Format::Db => {
            let mut connection = db::Connection::open(path)?;
            for stream in &written {
                let name = crate::names::stream(format, map, stream.leaf);
                if stream.rows.is_empty() {
                    db::delete_stream(&connection, &name)?;
                } else {
                    db::write_rows(&mut connection, &name, stream.kind, &stream.rows)?;
                }
                counts.insert(name, stream.rows.len());
            }
        }
        Format::Mcap => {
            let metadata = BTreeMap::from([
                ("premap.frame".to_string(), premap.frame.clone()),
                ("premap.world_frame".to_string(), premap.world_frame.clone()),
                ("premap.cloud_stream".to_string(), premap.cloud_stream.clone()),
                ("premap.odometry_stream".to_string(), premap.odometry_stream.clone()),
                ("premap.scan_context_source".to_string(), SCAN_CONTEXT_SOURCE.to_string()),
            ]);
            let channels: Vec<mcap_io::GeneratedChannel> = written
                .iter()
                .map(|stream| {
                    let name = crate::names::stream(format, map, stream.leaf);
                    counts.insert(name.clone(), stream.rows.len());
                    let mut channel = mcap_io::GeneratedChannel::lcm(&name, stream.kind, generation, stream.rows.iter().map(|r| (r.ts, r.payload.clone())).collect());
                    channel.metadata.extend(metadata.clone());
                    channel
                })
                .collect();
            mcap_io::append_generated(path, &channels)?;
        }
    }
    Ok(counts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use dimos_recording::lcm::{encode_odometry, encode_pose_stamped, encode_tf, encode_xyz_cloud, TfEdge};
    use nalgebra::{Translation3, UnitQuaternion};

    fn edge(ts: f64, parent: &str, child: &str, pose: &Iso) -> TfEdge {
        let (translation, rotation) = parts(pose);
        TfEdge { header: Header::at(ts, parent), child: child.into(), translation, rotation }
    }

    /// A room with walls 2 m outside an 8 m square and a few boxes inside, seen within 6 m of `at`, in the lidar frame.
    fn scan(at: &Iso) -> Vec<[f32; 3]> {
        let mut points = Vec::new();
        for i in 0..120 {
            for j in 0..12 {
                let (a, z) = (i as f64 * 0.1 - 2.0, j as f64 * 0.2 - 0.5);
                points.extend([[a, -2.0, z], [a, 10.0, z], [-2.0, a, z], [10.0, a, z], [a, 4.0 + (i % 7) as f64 * 0.05, z * 0.5]]);
            }
        }
        let here = at.translation.vector;
        points
            .into_iter()
            .filter(|p| (p[0] - here.x).hypot(p[1] - here.y) < 6.0)
            .map(|p| {
                let q = at.inverse() * nalgebra::Point3::new(p[0], p[1], p[2]);
                [q.x as f32, q.y as f32, q.z as f32]
            })
            .collect()
    }

    const MARKER: [f64; 3] = [3.0, -1.9, 0.4];

    /// Two laps of an 8 m square: tf (world -> odom -> lidar -> camera) is the truth, the Odometry stream GSC reads
    /// drifts in yaw; one AprilTag sighting from the camera at the first corner.
    fn fixture(dir: &Path, name: &str) -> std::path::PathBuf {
        let path = dir.join(name);
        let corners = [[0.0, 0.0], [8.0, 0.0], [8.0, 8.0], [0.0, 8.0], [0.0, 0.0]];
        let camera_mount = Iso::from_parts(Translation3::new(0.1, 0.0, 0.2), UnitQuaternion::identity());
        let (mut clouds, mut tfs, mut odometry, mut tags) = (Vec::new(), Vec::new(), Vec::new(), Vec::new());
        let (mut ts, mut drift_yaw) = (100.0, 0.0);
        for _lap in 0..2 {
            for leg in 0..4 {
                let (a, b) = (corners[leg], corners[leg + 1]);
                for step in 0..20 {
                    let s = step as f64 / 20.0;
                    let truth = Iso::from_parts(Translation3::new(a[0] + (b[0] - a[0]) * s, a[1] + (b[1] - a[1]) * s, 0.5), UnitQuaternion::identity());
                    drift_yaw += 0.0015;
                    let local = Iso::from_parts(Translation3::identity(), UnitQuaternion::from_euler_angles(0.0, 0.0, drift_yaw)) * truth;
                    ts += 0.5;
                    clouds.push((ts, encode_xyz_cloud(&Header::at(ts, "lidar"), &scan(&truth), None)));
                    tfs.push((ts, encode_tf(&[edge(ts, "world", "odom", &Iso::identity()), edge(ts, "odom", "lidar", &truth), edge(ts, "lidar", "camera", &camera_mount)])));
                    odometry.push((ts, encode_odometry(&Odometry { header: Header::at(ts, "odom"), child_frame_id: "lidar".into(), pose: pose_of(&local) })));
                    if tags.is_empty() && step == 5 {
                        let camera = truth * camera_mount;
                        let seen = camera.inverse() * Iso::from_parts(Translation3::new(MARKER[0], MARKER[1], MARKER[2]), UnitQuaternion::identity());
                        tags.push((ts, seen));
                    }
                }
            }
        }
        if name.ends_with(".db") {
            let mut connection = db::Connection::open(&path).unwrap();
            db::write_stream(&mut connection, "lidar", lcm::POINT_CLOUD2_TYPE, &clouds).unwrap();
            db::write_stream(&mut connection, "tf", lcm::TF_TYPE, &tfs).unwrap();
            db::write_stream(&mut connection, "odometry", lcm::ODOMETRY_TYPE, &odometry).unwrap();
            let rows: Vec<db::NewRow> = tags
                .iter()
                .map(|(ts, seen)| db::NewRow { ts: *ts, pose: Some(row_pose(seen)), tags: Some(serde_json::json!({ "marker_id": 21, "n_observations": 9 })), payload: encode_pose_stamped(&PoseStamped { header: Header::at(*ts, "camera"), pose: pose_of(seen) }) })
                .collect();
            db::write_rows(&mut connection, crate::tags::GROUPED_STREAM, lcm::POSE_STAMPED_TYPE, &rows).unwrap();
        } else {
            let mut messages: Vec<(&str, &str, &str, f64, Vec<u8>)> = Vec::new();
            messages.extend(clouds.into_iter().map(|(ts, p)| ("/lidar", "lcm", lcm::POINT_CLOUD2_TYPE, ts, p)));
            messages.extend(tfs.into_iter().map(|(ts, p)| ("/tf", "lcm", lcm::TF_TYPE, ts, p)));
            messages.extend(odometry.into_iter().map(|(ts, p)| ("/odometry", "lcm", lcm::ODOMETRY_TYPE, ts, p)));
            for (ts, seen) in &tags {
                messages.push(("april_tags", "lcm", lcm::POSE_STAMPED_TYPE, *ts, encode_pose_stamped(&PoseStamped { header: Header::at(*ts, "camera"), pose: pose_of(seen) })));
                messages.push(("april_tags/tags", "lcm", lcm::STRING_TYPE, *ts, lcm::encode_string(r#"{"marker_id":21,"n_observations":9}"#)));
            }
            messages.sort_by(|a, b| a.3.total_cmp(&b.3));
            mcap_io::write_fixture(&path, &messages);
        }
        path
    }

    fn payloads(recording: &Recording, stream: &str) -> Vec<(f64, Vec<u8>)> {
        let mut found = Vec::new();
        recording
            .for_each_payload_of(&[stream], None, |_, ts, _, payload| {
                found.push((ts, payload.to_vec()));
                Ok(true)
            })
            .unwrap();
        found
    }

    /// The GSC premap of a drifting double lap, through a .db and an .mcap: keyframes on GSC's rules at the tf's
    /// (true) poses, odometry edges from the drifting odometry, a loop closure where the second lap passes the first,
    /// GSC's descriptor of each stored cloud, and the tag placed in the map as a LocationConstraint.
    #[test]
    fn writes_a_premap_gsc_can_load() {
        let dir = tempfile::tempdir().unwrap();
        for name in ["laps.db", "laps.mcap"] {
            let path = fixture(dir.path(), name);
            let recording = Recording::open(&path).unwrap();
            let tree = crate::frames::tf_tree(&recording).unwrap();
            // the fixture's body is its lidar (no base_link in its tf)
            let options = PremapOptions { cloud_stream: if name.ends_with(".db") { "lidar" } else { "/lidar" }.into(), body_frame: "lidar".into(), ..Default::default() };
            let premap = compute(&recording, &tree, "world", "v1", &options, &PgoConfig::default(), 0.2, &mut |_| {}, &AtomicBool::new(false)).unwrap();
            drop(recording);
            assert_eq!(premap.frame, "lidar", "{name}");
            assert!(premap.odometry_stream.trim_start_matches('/') == "odometry", "{name}: found {}", premap.odometry_stream);
            let n = premap.keyframes.len();
            assert!(n > 20, "{name}: {n} keyframes");
            assert_eq!(premap.unplaced, 0);
            for pair in premap.keyframes.windows(2) {
                let moved = (pair[1].local.translation.vector - pair[0].local.translation.vector).norm();
                let turned = pair[1].local.rotation.angle_to(&pair[0].local.rotation).to_degrees();
                assert!(moved > 0.5 || turned > 10.0, "{name}: a keyframe {moved} m / {turned} deg after the last");
            }
            for keyframe in &premap.keyframes {
                assert!(keyframe.cloud.len() >= 2000, "{name}: {} points", keyframe.cloud.len());
                // placed on the truth (the tf), not on the drifting odometry
                assert!(keyframe.pose.translation.z == 0.5 && keyframe.pose.rotation.angle() < 1e-9, "{name}");
            }
            let odometry_edges: Vec<&Edge> = premap.edges.iter().filter(|e| !e.is_loop).collect();
            let loops: Vec<&Edge> = premap.edges.iter().filter(|e| e.is_loop).collect();
            assert_eq!(odometry_edges.len(), n - 1);
            assert!(odometry_edges.iter().all(|e| e.to == e.from + 1));
            // every edge is exactly the solved poses' relative pose (the saved map is the graph's zero-cost point)
            for e in &premap.edges {
                let between = premap.keyframes[e.from].pose.inverse() * premap.keyframes[e.to].pose;
                let off = e.relative.inverse() * between;
                assert!(off.translation.vector.norm() < 1e-12 && off.rotation.angle() < 1e-12, "{name}: edge {} -> {}", e.from, e.to);
            }
            // not the drifting odometry's step
            let e = odometry_edges[30];
            let step = premap.keyframes[e.from].local.inverse() * premap.keyframes[e.to].local;
            assert!(e.relative.rotation.angle() < 1e-9 && step.rotation.angle() > 1e-3, "{name}: {} vs {}", e.relative.rotation.angle(), step.rotation.angle());
            assert!(!loops.is_empty(), "{name}: no loop closure");
            for l in &loops {
                assert!(l.covariance[0] > 0.0 && l.covariance[35] > 0.0);
            }
            assert_eq!(premap.landmarks.len(), 1);
            let tag = &premap.landmarks[0];
            assert_eq!((tag.to_id.as_str(), tag.frame_id.as_str(), tag.map_id.as_str(), tag.kind.as_str()), ("apriltag/21", "world", "v1", "apriltag"));
            assert!((0..3).all(|i| (tag.pose.position[i] - MARKER[i]).abs() < 1e-6), "{name}: {:?}", tag.pose.position);
            assert!(tag.covariance[0] == -1.0 && (tag.covariance[21] - 0.0025).abs() < 1e-12);

            // written and read back
            let counts = write(&path, "v1", &premap, &options, 1.0).unwrap();
            let format = dimos_recording::format_of(&path).unwrap();
            let stream = |leaf: &str| crate::names::stream(format, "v1", leaf);
            assert_eq!(counts[&stream(KEYFRAMES)], n);
            assert_eq!(counts[&stream(LOOP_EDGES)], loops.len());
            // GSC's calibration: one JSON, both kinds of fit, reaching GSC's accept bar on a looped room
            let calibration = premap.calibration.as_ref().expect("a calibration");
            assert_eq!(counts[&stream(CALIBRATION)], 1, "{name}");
            assert!(!calibration.right.is_empty() && !calibration.wrong.is_empty() && calibration.sigma > 0.0, "{name}");
            assert!(calibration.max_confidence() >= accept_bar(&PremapOptions::default()), "{name}");
            let recording = Recording::open(&path).unwrap();
            let mut clouds = Vec::new();
            recording
                .for_each(&stream(KEYFRAMES), |_, message, _| {
                    if let Message::Cloud(cloud) = message {
                        clouds.push(cloud);
                    }
                    Ok(true)
                })
                .unwrap();
            assert_eq!(clouds.len(), n);
            assert_eq!(clouds[2].frame_id, "keyframe/2");
            let mut poses = Vec::new();
            recording
                .for_each(&stream(KEYFRAME_POSES), |_, message, _| {
                    if let Message::PoseStamped(pose) = message {
                        poses.push(pose);
                    }
                    Ok(true)
                })
                .unwrap();
            assert_eq!(poses.len(), n);
            assert_eq!(poses[0].header.frame_id, "world");
            // the odometry pose of each keyframe, in the odometry's frame
            let odometry = payloads(&recording, &stream(KEYFRAME_ODOMETRY));
            assert_eq!(odometry.len(), n);
            let first = lcm::decode_pose_stamped(&odometry[3].1).unwrap();
            assert_eq!(first.header.frame_id, "odom");
            let local = iso(first.pose.position, first.pose.orientation);
            assert!((local.inverse() * premap.keyframes[3].local).translation.vector.norm() < 1e-9);
            let edges = payloads(&recording, &stream(LOOP_EDGES));
            let first = lcm::decode_odometry(&edges[0].1).unwrap();
            assert_eq!((first.header.frame_id.clone(), first.child_frame_id.clone()), (keyframe_frame(loops[0].from), keyframe_frame(loops[0].to)));
            let descriptors = payloads(&recording, &stream(SCAN_CONTEXT));
            assert_eq!(descriptors.len(), n);
            // the stored descriptor is GSC's descriptor of the stored cloud, at the stored grid
            let k = 7;
            let stored: serde_json::Value = serde_json::from_str(&lcm::decode_string(&descriptors[k].1).unwrap()).unwrap();
            let config = descriptor::Config {
                n_rings: 20,
                n_sectors: 60,
                max_range_m: stored["max_range_m"].as_f64().unwrap(),
                candidate_top_k: 10,
                match_threshold: 0.4,
                lidar_height_m: 2.0,
            };
            let expected = descriptor::make_descriptor(&clouds[k].points, &config);
            let read: Vec<f32> = stored["descriptor"].as_array().unwrap().iter().map(|v| v.as_f64().unwrap() as f32).collect();
            assert_eq!(read.len(), 20 * 60);
            assert!(read.iter().zip(&expected.data).all(|(a, b)| a.to_bits() == b.to_bits()), "{name}: descriptor {k}");
            let landmarks = payloads(&recording, &stream(LANDMARKS));
            assert_eq!(lcm::decode_location_constraint(&landmarks[0].1).unwrap(), *tag);
        }
    }

    /// A world point on the fixture room's walls or its row of boxes (within `tolerance` m).
    fn on_the_room(p: [f32; 3], tolerance: f32) -> bool {
        let near = |a: f32, b: f32| (a - b).abs() < tolerance;
        near(p[0], -2.0) || near(p[0], 10.0) || near(p[1], -2.0) || near(p[1], 10.0) || (p[1] > 4.0 - tolerance && p[1] < 4.3 + tolerance)
    }

    /// One stream carrying two lidars (the M20's front + rear, each scan in its own frame, mounted facing opposite
    /// ways on base_link): the premap and the tf step's scans put every scan through its own frame's mount, so each
    /// lands on the room's walls; a frame tf can't mount is an error naming it.
    #[test]
    fn a_stream_of_two_lidars_uses_each_scans_frame() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("two_lidars.mcap");
        let front = Iso::from_parts(Translation3::new(0.4, 0.0, 0.1), UnitQuaternion::identity());
        let rear = Iso::from_parts(Translation3::new(-0.4, 0.0, 0.1), UnitQuaternion::from_euler_angles(0.0, 0.0, std::f64::consts::PI));
        let mut messages: Vec<(&str, &str, &str, f64, Vec<u8>)> = Vec::new();
        let corners = [[0.0, 0.0], [8.0, 0.0], [8.0, 8.0], [0.0, 8.0], [0.0, 0.0]];
        let mut ts = 100.0;
        for leg in 0..4 {
            let (a, b) = (corners[leg], corners[leg + 1]);
            for step in 0..20 {
                let s = step as f64 / 20.0;
                let body = Iso::from_parts(Translation3::new(a[0] + (b[0] - a[0]) * s, a[1] + (b[1] - a[1]) * s, 0.5), UnitQuaternion::from_euler_angles(0.0, 0.0, leg as f64 * 0.3));
                ts += 0.5;
                messages.push(("/tf", "lcm", lcm::TF_TYPE, ts, encode_tf(&[edge(ts, "world", "odom", &Iso::identity()), edge(ts, "odom", "base_link", &body), edge(ts, "base_link", "front_lidar", &front), edge(ts, "base_link", "rear_lidar", &rear)])));
                messages.push(("/odometry", "lcm", lcm::ODOMETRY_TYPE, ts, encode_odometry(&Odometry { header: Header::at(ts, "odom"), child_frame_id: "base_link".into(), pose: pose_of(&body) })));
                let (frame, mount) = if step % 2 == 0 { ("front_lidar", &front) } else { ("rear_lidar", &rear) };
                messages.push(("/lidar", "lcm", lcm::POINT_CLOUD2_TYPE, ts, encode_xyz_cloud(&Header::at(ts, frame), &scan(&(body * mount)), None)));
            }
        }
        mcap_io::write_fixture(&path, &messages);
        let recording = Recording::open(&path).unwrap();
        let tree = crate::frames::tf_tree(&recording).unwrap();

        // the premap: GSC's keyframe clouds (base_link) at their placed poses
        let options = PremapOptions { cloud_stream: "/lidar".into(), ..Default::default() };
        let premap = compute(&recording, &tree, "world", "v1", &options, &PgoConfig::default(), 0.2, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!((premap.frame.as_str(), premap.odometry_stream.trim_start_matches('/')), ("base_link", "odometry"));
        assert!(premap.keyframes.len() >= 4, "{} keyframes", premap.keyframes.len());
        for keyframe in &premap.keyframes {
            let off: Vec<_> = keyframe.cloud.iter().map(|p| crate::tf::transform_point(&keyframe.pose, *p)).filter(|p| !on_the_room(*p, 0.1)).collect();
            assert!(off.is_empty(), "keyframe at {}: {} of {} points off the walls, e.g. {:?}", keyframe.ts, off.len(), keyframe.cloud.len(), off.first());
        }

        // the tf step: every scan in the plan's sensor frame, at that frame's pose
        let analysis = crate::frames::analyze(&recording, &tree).unwrap();
        let correct_options = crate::correct::CorrectOptions::default();
        let plan = crate::correct::plan(&analysis, &correct_options).unwrap();
        assert_eq!((plan.sensor_frame.as_str(), plan.odometry_child.as_str()), ("front_lidar", "base_link"));
        let mut scans = 0;
        crate::correct::for_each_scan(&recording, &tree, &plan, &correct_options, &mut |_, _| {}, &AtomicBool::new(false), |scan| {
            scans += 1;
            let off = scan.points.iter().map(|p| crate::tf::transform_point(&scan.pose, *p)).filter(|p| !on_the_room(*p, 0.01)).count();
            assert_eq!(off, 0, "scan at {}: {off} of {} points off the walls", scan.ts, scan.points.len());
            Ok(())
        })
        .unwrap();
        assert_eq!(scans, 80);
        drop(recording);

        // a scan in a frame tf doesn't mount: both steps name it
        let mut unmounted = messages.clone();
        unmounted.push(("/lidar", "lcm", lcm::POINT_CLOUD2_TYPE, 120.0, encode_xyz_cloud(&Header::at(120.0, "side_lidar"), &[[1.0, 0.0, 0.0]], None)));
        unmounted.sort_by(|a, b| a.3.total_cmp(&b.3));
        let path = dir.path().join("unmounted.mcap");
        mcap_io::write_fixture(&path, &unmounted);
        let recording = Recording::open(&path).unwrap();
        let tree = crate::frames::tf_tree(&recording).unwrap();
        let error = compute(&recording, &tree, "world", "v1", &options, &PgoConfig::default(), 0.2, &mut |_| {}, &AtomicBool::new(false)).unwrap_err();
        assert!(format!("{error:#}").contains("side_lidar"), "{error:#}");
        let error = crate::correct::for_each_scan(&recording, &tree, &plan, &correct_options, &mut |_, _| {}, &AtomicBool::new(false), |_| Ok(())).unwrap_err();
        assert!(format!("{error:#}").contains("side_lidar"), "{error:#}");
    }

    /// The odometry between two samples is interpolated to the scan's stamp, never the newest one before it.
    #[test]
    fn a_scan_takes_the_odometry_at_its_stamp() {
        let at = |x: f64, yaw: f64| Iso::from_parts(Translation3::new(x, 0.0, 0.0), UnitQuaternion::from_euler_angles(0.0, 0.0, yaw));
        let trajectory = vec![(10.0, at(0.0, 0.0)), (10.1, at(0.1, 0.2))];
        let mid = interpolated(&trajectory, 10.025).unwrap();
        assert!((mid.translation.x - 0.025).abs() < 1e-9 && (mid.rotation.euler_angles().2 - 0.05).abs() < 1e-9);
        assert_eq!(interpolated(&trajectory, 10.1), Some(at(0.1, 0.2)));
        assert_eq!((interpolated(&trajectory, 9.99), interpolated(&trajectory, 10.2)), (None, None));
    }

    /// The premap's scans: named ones first, then dimSLAM's deskewed ones (the stack's deskewed_cloud, then the Map
    /// Editor's /dimslam_lidar + /dimslam_odometry), else the raw scans, which dimSLAM should deskew when their points
    /// carry times and it can run.
    #[test]
    fn the_premap_builds_from_dimslams_deskewed_scans() {
        let dir = tempfile::tempdir().unwrap();
        let timed = |ts: f64| {
            let mut cloud = lcm::decode_point_cloud2(&encode_xyz_cloud(&Header::at(ts, "lidar"), &[[1.0, 0.0, 0.0]], None)).unwrap();
            cloud.fields.push(lcm::PointField { name: "offset_time".into(), offset: cloud.point_step, datatype: 6, count: 1 });
            cloud.point_step += 4;
            cloud.row_step = cloud.point_step;
            cloud.data.extend(5_000_000u32.to_le_bytes());
            lcm::encode_point_cloud2(&cloud)
        };
        let odometry = encode_odometry(&Odometry { header: Header::at(1.0, "odom"), child_frame_id: "base_link".into(), pose: pose_of(&Iso::identity()) });
        let write = |name: &str, extra: Vec<(&str, &str, &str, f64, Vec<u8>)>| {
            let path = dir.path().join(name);
            let mut messages: Vec<(&str, &str, &str, f64, Vec<u8>)> = vec![("/lidar", "lcm", lcm::POINT_CLOUD2_TYPE, 1.0, timed(1.0)), ("/odom", "lcm", lcm::ODOMETRY_TYPE, 1.0, odometry.clone())];
            messages.extend(extra);
            mcap_io::write_fixture(&path, &messages);
            Recording::open(&path).unwrap()
        };
        let options = PremapOptions::default();
        let raw = write("raw.mcap", vec![]);
        assert_eq!(pick_source(&raw, &options, "/lidar", true).unwrap(), Err("/lidar".to_string()), "timed points + an IMU: dimSLAM first");
        let as_is = pick_source(&raw, &options, "/lidar", false).unwrap().unwrap();
        assert!(as_is.cloud_stream == "/lidar" && as_is.note.contains("no IMU"), "{as_is:?}");
        let cloud = encode_xyz_cloud(&Header::at(1.1, "lidar"), &[[1.0, 0.0, 0.0]], None);
        let editor = write("editor.mcap", vec![(crate::dimslam::CLOUD_TOPIC, "lcm", lcm::POINT_CLOUD2_TYPE, 1.1, cloud.clone()), (crate::dimslam::ODOMETRY_TOPIC, "lcm", lcm::ODOMETRY_TYPE, 1.1, odometry.clone())]);
        let source = pick_source(&editor, &options, "/lidar", true).unwrap().unwrap();
        assert_eq!((source.cloud_stream.as_str(), source.odometry_stream.as_str()), (crate::dimslam::CLOUD_TOPIC, crate::dimslam::ODOMETRY_TOPIC));
        let stack = write("stack.mcap", vec![("/deskewed_cloud", "lcm", lcm::POINT_CLOUD2_TYPE, 1.1, cloud.clone()), (crate::dimslam::CLOUD_TOPIC, "lcm", lcm::POINT_CLOUD2_TYPE, 1.1, cloud)]);
        assert_eq!(pick_source(&stack, &options, "/lidar", true).unwrap().unwrap().cloud_stream, "/deskewed_cloud");
        let named = PremapOptions { cloud_stream: "/lidar".into(), ..Default::default() };
        assert_eq!(pick_source(&stack, &named, "/lidar", true).unwrap().unwrap().cloud_stream, "/lidar");
    }
}
