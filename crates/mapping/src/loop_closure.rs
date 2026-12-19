//! Loop closure as one pipeline: a start, then icp_stitch's ICP refinement seeded from it.
//!
//! - Start, AprilTags: when some tag is seen on two visits at least `tag_revisit_gap_s` apart (no sighting of it in
//!   between), the AprilTag pose graph (icp_stitch stage 1 / gsc_pgo offline_pgo.py: odometry chain + quality-weighted
//!   tag landmark factors) is solved.
//! - Start, GSC: otherwise GSC (dimos gsc_pgo, in process, its default config: scan-context place recognition, ICP
//!   verified closures, GNC) runs over every scan; its solved keyframes give the start, and its kept closures stay in
//!   the graph.
//! - Refinement: icp_stitch's ICP stage (`stitch.rs`): revisit candidates by the start's positions, body-frame submaps,
//!   point-to-plane ICP, each accepted registration a Huber between factor; the whole graph re-solved from the start.
//!
//! Inputs are plain data (scans with their raw poses, tag detections with their camera mount), so the Map Editor's tf
//! step and lite_record's post_process run the same code.
use crate::apriltag::{rejected_by, Detection};
use crate::build::{Cancelled, Progress};
use crate::correct::{pose_at, tag_information, CorrectOptions, Keyframe, SolveReport};
use crate::graph::{diagonal, Graph};
use crate::stitch;
use crate::tf::Iso;
use anyhow::{bail, Result};
use nalgebra::{Matrix6, UnitQuaternion, Vector3, Vector6};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashSet};
use std::sync::atomic::{AtomicBool, Ordering};

/// Where the scans come from: each scan's time, raw pose (parent ← sensor, the odometry) and points in the sensor frame,
/// in time order. Read twice (the start, then the submaps).
pub trait ScanSource {
    fn for_each_scan(&mut self, each: &mut dyn FnMut(f64, &Iso, &[[f32; 3]]) -> Result<()>) -> Result<()>;
}

/// One tag glimpse and where its camera sat on the sensor at that time (sensor ← camera optical frame).
#[derive(Debug, Clone)]
pub struct TagGlimpse {
    pub detection: Detection,
    pub sensor_camera: Iso,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "lowercase")]
pub enum StartKind {
    #[default]
    Tags,
    Gsc,
}

impl std::fmt::Display for StartKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            StartKind::Tags => "AprilTag PGO",
            StartKind::Gsc => "GSC PGO",
        })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct StartChoice {
    pub kind: StartKind,
    pub reason: String,
}

/// The glimpses the tag graph would use: gated, excluded markers dropped.
pub fn usable_glimpses<'a>(glimpses: &'a [TagGlimpse], options: &CorrectOptions) -> Vec<&'a TagGlimpse> {
    glimpses.iter().filter(|g| !options.exclude_tags.contains(&g.detection.marker_id) && rejected_by(&g.detection, &options.gates).is_none()).collect()
}

/// Tags when some marker's usable glimpses have a gap of at least `revisit_gap_s` (it was left and come back to),
/// else GSC.
pub fn choose_start(glimpses: &[&TagGlimpse], revisit_gap_s: f64) -> StartChoice {
    if glimpses.is_empty() {
        return StartChoice { kind: StartKind::Gsc, reason: "no usable AprilTag glimpses".into() };
    }
    let mut times: BTreeMap<i64, Vec<f64>> = BTreeMap::new();
    for glimpse in glimpses {
        times.entry(glimpse.detection.marker_id).or_default().push(glimpse.detection.ts);
    }
    // per marker: its longest absence (s) and when it began
    let mut best: Option<(i64, f64, f64)> = None;
    for (marker, list) in &mut times {
        list.sort_by(|a, b| a.total_cmp(b));
        for pair in list.windows(2) {
            let gap = pair[1] - pair[0];
            if best.is_none_or(|(_, longest, _)| gap > longest) {
                best = Some((*marker, gap, pair[0]));
            }
        }
    }
    let first = glimpses.iter().map(|g| g.detection.ts).fold(f64::INFINITY, f64::min);
    match best {
        Some((marker, gap, left)) if gap >= revisit_gap_s => StartChoice {
            kind: StartKind::Tags,
            reason: format!("tag {marker} was seen again {gap:.0} s after it was left (at {:.0} s and {:.0} s), at least the {revisit_gap_s:.0} s a revisit needs", left - first, left + gap - first),
        },
        Some((marker, gap, _)) => StartChoice { kind: StartKind::Gsc, reason: format!("no tag was seen on two visits {revisit_gap_s:.0} s apart ({} tag(s); the longest absence, tag {marker}'s, was {gap:.0} s)", times.len()) },
        None => StartChoice { kind: StartKind::Gsc, reason: format!("no tag was seen on two visits {revisit_gap_s:.0} s apart ({} tag(s), each glimpsed once)", times.len()) },
    }
}

/// A closure the refinement graph holds besides the odometry: from GSC (kept by its GNC) or icp_stitch's ICP stage.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClosureRecord {
    pub from: String,
    pub first_ts: f64,
    pub second_ts: f64,
    pub fitness: f64,
    pub rmse_m: f64,
    /// how far the registration moved the second keyframe from where the start put it (m)
    pub yank_m: f64,
}

pub struct Outcome {
    pub keyframes: Vec<Keyframe>,
    pub start: StartChoice,
    /// the start's poses at the keyframes (before the refinement)
    pub start_poses: Vec<Iso>,
    pub closures: Vec<ClosureRecord>,
    /// every ICP pair registered, accepted or not (icp_stitch's --log-pairs)
    pub tried: Vec<ClosureRecord>,
    pub report: SolveReport,
}

/// The rig's speed (m/s, °/s) at `ts` from the trajectory around it: what the tag motion gate reads when a glimpse came
/// without one.
pub fn speed_at(trajectory: &[(f64, Iso)], ts: f64) -> (f64, f64) {
    if trajectory.len() < 2 {
        return (-1.0, -1.0);
    }
    let after = trajectory.partition_point(|(t, _)| *t < ts).clamp(1, trajectory.len() - 1);
    let (a, b) = (&trajectory[after - 1], &trajectory[after]);
    let dt = b.0 - a.0;
    if dt <= 0.0 {
        return (-1.0, -1.0);
    }
    ((b.1.translation.vector - a.1.translation.vector).norm() / dt, (a.1.inverse() * b.1).rotation.angle().to_degrees() / dt)
}

/// The fixed rotation (sensor ← level body) whose z is the trajectory's mean world up: GSC's scan context bins the
/// body-frame cloud around z, so a tilted sensor is handed to it levelled. Identity for a level sensor.
pub fn level_mount(trajectory: &[(f64, Iso)]) -> Iso {
    let up: Vector3<f64> = trajectory.iter().map(|(_, pose)| pose.rotation.inverse() * Vector3::z()).sum();
    let mount = UnitQuaternion::rotation_between(&Vector3::z(), &up.normalize()).unwrap_or_else(UnitQuaternion::identity);
    Iso::from_parts(nalgebra::Translation3::identity(), mount)
}

fn gsc_pose(pose: &Iso) -> ([[f64; 3]; 3], [f64; 3]) {
    let m = pose.rotation.to_rotation_matrix();
    let t = pose.translation.vector;
    (std::array::from_fn(|i| std::array::from_fn(|j| m[(i, j)])), [t.x, t.y, t.z])
}

fn iso_of(rotation: &[[f64; 3]; 3], translation: &[f64; 3]) -> Iso {
    let matrix = nalgebra::Matrix3::from_fn(|i, j| rotation[i][j]);
    let rotation = UnitQuaternion::from_rotation_matrix(&nalgebra::Rotation3::from_matrix_unchecked(matrix));
    Iso::from_parts(nalgebra::Translation3::new(translation[0], translation[1], translation[2]), rotation)
}

/// GSC's solve over the scans: its keyframes (time, raw body pose, solved body pose) and kept closures
/// (target id, source id, measured target ← source), body = sensor · `mount`.
pub struct GscResult {
    /// by GSC keyframe id (the closures' ids); a keyframe GSC simplified away is None
    pub by_id: Vec<Option<(f64, Iso, Iso)>>,
    /// the ones still there, in time order
    pub keyframes: Vec<(f64, Iso, Iso)>,
    pub closures: Vec<(usize, usize, Iso)>,
    pub committed: usize,
}

/// GSC (default config) driven the way its offline replay (pgo-eval) drives it: every scan to `add_key_pose`, on a
/// keyframe the closure search and the due solve, `finish` at the end of the data.
pub fn run_gsc(scans: &mut dyn ScanSource, mount: &Iso, config: dimos_gsc_pgo::config::Config, trajectory: &mut Vec<(f64, Iso)>, progress: &mut dyn FnMut(usize, usize), cancel: &AtomicBool) -> Result<GscResult> {
    let mut gsc = dimos_gsc_pgo::gsc_pgo::GscPgo::new(config);
    let mount_inverse = mount.inverse();
    let (mount_rotation, mount_translation) = gsc_pose(&mount_inverse);
    let level = *mount == Iso::identity();
    scans.for_each_scan(&mut |ts, pose, points| {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow::anyhow!(Cancelled));
        }
        trajectory.push((ts, *pose));
        let cloud = if level { points.to_vec() } else { dimos_gsc_pgo::pointcloud::transform_cloud(points, &mount_rotation, &mount_translation) };
        let (rotation, translation) = gsc_pose(&(pose * mount));
        let mut stamped = dimos_gsc_pgo::gsc_pgo::PoseWithTime::new(rotation, translation);
        let seconds = ts.floor();
        stamped.set_time(seconds as i32, ((ts - seconds) * 1e9) as u32);
        let scan = dimos_gsc_pgo::gsc_pgo::CloudWithPose { cloud: Some(std::sync::Arc::new(cloud)), pose: stamped };
        if gsc.add_key_pose(&scan) {
            gsc.search_for_closure_pairs();
            gsc.wait_for_due_solve();
            progress(gsc.key_poses().len(), gsc.committed_closures().len());
        }
        Ok(())
    })?;
    gsc.finish();
    let key_poses = gsc.key_poses();
    let by_id: Vec<Option<(f64, Iso, Iso)>> = (0..key_poses.len())
        .map(|k| {
            let key = key_poses.get(k);
            (!key_poses.is_removed(k)).then(|| (key.time, iso_of(&key.rotation_local, &key.translation_local), iso_of(&key.rotation_global, &key.translation_global)))
        })
        .collect();
    let keyframes: Vec<(f64, Iso, Iso)> = by_id.iter().flatten().copied().collect();
    let committed = gsc.committed_closures();
    let closures = committed
        .iter()
        .filter(|c| c.gnc_weight > dimos_gsc_pgo::solve::gnc::KEPT_WEIGHT && !key_poses.is_removed(c.source_id) && !key_poses.is_removed(c.target_id))
        .map(|c| (c.target_id, c.source_id, iso_of(&c.rotation_offset, &c.translation_offset)))
        .collect();
    Ok(GscResult { by_id, keyframes, closures, committed: committed.len() })
}

/// The world-side correction (solved · raw⁻¹) at `ts`, interpolated between `keyframes` (time, raw, solved), held past
/// the ends.
fn correction_between(keyframes: &[(f64, Iso, Iso)], ts: f64) -> Iso {
    let correction = |k: &(f64, Iso, Iso)| k.2 * k.1.inverse();
    let index = keyframes.partition_point(|k| k.0 < ts);
    if index == 0 {
        return correction(&keyframes[0]);
    }
    if index >= keyframes.len() {
        return correction(&keyframes[keyframes.len() - 1]);
    }
    let (a, b) = (&keyframes[index - 1], &keyframes[index]);
    crate::tf::interpolate(&correction(a), &correction(b), if b.0 > a.0 { (ts - a.0) / (b.0 - a.0) } else { 0.0 })
}

fn nearest(times: &[f64], ts: f64) -> usize {
    let index = times.partition_point(|t| *t < ts);
    [index.saturating_sub(1), index.min(times.len() - 1)].into_iter().min_by(|a, b| (times[*a] - ts).abs().total_cmp(&(times[*b] - ts).abs())).unwrap()
}

/// The pipeline. `glimpses` may be empty (no camera, tags off). Progress stages: start, refinement, solve.
/// `seams`: times where the odometry is not one continuous estimate (an estimator restarted after a data gap and
/// joined to the one before by registration, not by integration). The graph's link across a seam is weighted as a
/// registration (icp_stitch's ICP closure noise, Huber), not as odometry, so the loops can move it.
pub fn close_loops(scans: &mut dyn ScanSource, glimpses: &[TagGlimpse], seams: &[f64], options: &CorrectOptions, progress: &mut dyn FnMut(Progress), cancel: &AtomicBool) -> Result<Outcome> {
    let stage = |name: &str, index: usize, done: u64, total: u64, note: String| Progress { overall: None, stage: name.into(), stage_index: index, stage_count: 3, done, total, note };
    let usable = usable_glimpses(glimpses, options);
    let start = choose_start(&usable, options.tag_revisit_gap_s);
    let mut report = SolveReport { start: Some(start.kind), start_reason: start.reason.clone(), ..SolveReport::default() };
    report.notes.push(format!("start: {} ({})", start.kind, start.reason));

    // pass 1: the trajectory, and GSC's solve when it is the start
    let mut trajectory: Vec<(f64, Iso)> = Vec::new();
    let mut gsc = None;
    match start.kind {
        StartKind::Gsc => {
            progress(stage("Closing loops: GSC", 0, 0, 1, String::new()));
            // the trajectory is needed for the level mount before GSC sees a scan: a cheap first look
            let mut first_look = Vec::new();
            scans.for_each_scan(&mut |ts, pose, _| {
                first_look.push((ts, *pose));
                Ok(())
            })?;
            let mount = level_mount(&first_look);
            drop(first_look);
            let result = run_gsc(scans, &mount, dimos_gsc_pgo::config::Config::default(), &mut trajectory, &mut |keyframes, closures| {
                progress(stage("Closing loops: GSC", 0, keyframes as u64, 0, format!("{keyframes} keyframes, {closures} closures")));
            }, cancel)?;
            if result.keyframes.len() < 2 {
                bail!("GSC made {} keyframes: too little motion to close loops", result.keyframes.len());
            }
            report.notes.push(format!("GSC: {} keyframes, {} closures committed, {} kept by its GNC", result.keyframes.len(), result.committed, result.closures.len()));
            gsc = Some((result, mount));
        }
        StartKind::Tags => {
            progress(stage("Closing loops: reading the trajectory", 0, 0, 1, String::new()));
            scans.for_each_scan(&mut |ts, pose, _| {
                if cancel.load(Ordering::Relaxed) {
                    return Err(anyhow::anyhow!(Cancelled));
                }
                trajectory.push((ts, *pose));
                Ok(())
            })?;
        }
    }
    trajectory.sort_by(|a, b| a.0.total_cmp(&b.0));
    report.scans = trajectory.len();

    // keyframes (icp_stitch's) and the graph's odometry chain
    let indices = stitch::select_keyframes(&trajectory, options.keyframe_translation_m, options.keyframe_rotation_deg);
    if indices.len() < 2 {
        bail!("{} keyframes: too little motion to close loops", indices.len());
    }
    let times: Vec<f64> = indices.iter().map(|&i| trajectory[i].0).collect();
    let raw: Vec<Iso> = indices.iter().map(|&i| trajectory[i].1).collect();
    let mut graph = Graph::default();
    for pose in &raw {
        graph.add(*pose);
    }
    let noise = &options.odometry;
    let odometry = diagonal([noise.roll_pitch_var, noise.roll_pitch_var, noise.yaw_var, noise.xy_var, noise.xy_var, noise.z_var]);
    let seam_information = closure_information(options);
    let mut seams_in_graph = 0;
    for k in 1..raw.len() {
        let across_seam = seams.iter().any(|t| *t > times[k - 1] && *t <= times[k]);
        if across_seam {
            seams_in_graph += 1;
            graph.between(k - 1, k, raw[k - 1].inverse() * raw[k], seam_information, Some(options.stitch.icp_huber_delta));
        } else {
            graph.between(k - 1, k, raw[k - 1].inverse() * raw[k], odometry, None);
        }
    }
    if !seams.is_empty() {
        report.notes.push(format!("{seams_in_graph} odometry seam(s) linked as registrations, not odometry"));
    }
    let mut closures = Vec::new();
    let mut placed_glimpses = Vec::new();

    // the start
    let start_poses: Vec<Iso> = match start.kind {
        StartKind::Tags => {
            // one factor per (keyframe, marker): its sharpest-fitting glimpse, moved to the keyframe through the odometry
            let mut best: BTreeMap<(usize, i64), (&TagGlimpse, Iso)> = BTreeMap::new();
            for glimpse in &usable {
                let Some(raw_pose) = pose_at(&trajectory, glimpse.detection.ts) else { continue };
                let t = glimpse.detection.t_cam_marker;
                let sensor_tag = glimpse.sensor_camera * crate::tf::iso([t[0], t[1], t[2]], [t[3], t[4], t[5], t[6]]);
                placed_glimpses.push((glimpse.detection.marker_id, glimpse.detection.ts, raw_pose * sensor_tag));
                let keyframe = nearest(&times, glimpse.detection.ts);
                let base_tag = raw[keyframe].inverse() * raw_pose * sensor_tag;
                let entry = best.entry((keyframe, glimpse.detection.marker_id)).or_insert((glimpse, base_tag));
                if glimpse.detection.reproj_px < entry.0.detection.reproj_px {
                    *entry = (glimpse, base_tag);
                }
            }
            let mut landmarks: BTreeMap<i64, usize> = BTreeMap::new();
            for ((keyframe, marker), (glimpse, base_tag)) in &best {
                let landmark = *landmarks.entry(*marker).or_insert_with(|| graph.add(raw[*keyframe] * base_tag));
                graph.between(*keyframe, landmark, *base_tag, tag_information(base_tag, glimpse.detection.distance_m, glimpse.detection.reproj_px), None);
            }
            report.tag_factors = best.len();
            report.markers = landmarks.keys().copied().collect();
            progress(stage("Closing loops: AprilTag PGO", 0, 0, 1, format!("{} keyframes, {} tag factors", raw.len(), best.len())));
            graph.optimize_sparse(options.stitch.lm_max_iterations.max(1), &|| cancel.load(Ordering::Relaxed));
            report.notes.push(format!("AprilTag PGO: {} keyframes, {} tag factors on {} tag(s)", raw.len(), best.len(), landmarks.len()));
            graph.values[..raw.len()].to_vec()
        }
        StartKind::Gsc => {
            let (result, mount) = gsc.as_ref().unwrap();
            let start: Vec<Iso> = raw.iter().zip(&times).map(|(pose, ts)| correction_between(&result.keyframes, *ts) * pose).collect();
            for (k, pose) in start.iter().enumerate() {
                graph.values[k] = *pose;
            }
            // GSC's kept closures, moved from its keyframes (body = sensor · mount) onto the nearest of ours through the
            // raw odometry: ours_a⁻¹ · gsc_t · (measured in sensor frames) · gsc_s⁻¹ · ours_b
            let information = closure_information(options);
            let mut largest_residual: f64 = 0.0;
            for (target, source, measured) in &result.closures {
                let (Some(Some(gt)), Some(Some(gs))) = (result.by_id.get(*target), result.by_id.get(*source)) else { continue };
                let (a, b) = (nearest(&times, gt.0), nearest(&times, gs.0));
                if a == b {
                    continue;
                }
                let sensor_measured = mount * measured * mount.inverse();
                let (gsc_target_raw, gsc_source_raw) = (gt.1 * mount.inverse(), gs.1 * mount.inverse());
                let between = raw[a].inverse() * gsc_target_raw * sensor_measured * gsc_source_raw.inverse() * raw[b];
                largest_residual = largest_residual.max(crate::graph::residual(&start[a], &start[b], &between).fixed_rows::<3>(3).norm());
                graph.between(a, b, between, information, Some(options.stitch.icp_huber_delta));
                closures.push(ClosureRecord { from: "gsc".into(), first_ts: gt.0, second_ts: gs.0, fitness: f64::NAN, rmse_m: f64::NAN, yank_m: crate::graph::residual(&start[a], &start[b], &between).fixed_rows::<3>(3).norm() });
            }
            report.notes.push(format!("{} GSC closures in the graph (largest disagreement with GSC's own solve {largest_residual:.2} m)", closures.len()));
            start
        }
    };
    let start_poses = if options.manual_edges.is_empty() {
        start_poses
    } else {
        add_manual_edges(scans, &mut graph, &trajectory, &times, &raw, &start_poses, options, &mut report, cancel)?
    };
    let start_shift = start_poses.iter().zip(&raw).map(|(s, r)| (s * r.inverse()).translation.vector.norm()).fold(0.0, f64::max);
    report.notes.push(format!("the start moved keyframes by up to {start_shift:.2} m"));
    if cancel.load(Ordering::Relaxed) {
        return Err(anyhow::anyhow!(Cancelled));
    }

    // the refinement: icp_stitch's ICP stage from the start
    let positions: Vec<Vector3<f64>> = start_poses.iter().map(|p| p.translation.vector).collect();
    let (all_candidates, pairs) = stitch::candidate_pairs(&positions, &times, &options.stitch);
    report.icp_candidates = all_candidates;
    report.icp_pairs = pairs.len();
    let mut accepted = 0;
    let mut tried = Vec::new();
    if !pairs.is_empty() {
        let involved: HashSet<usize> = pairs.iter().flat_map(|&(a, b)| [a, b]).collect();
        let mut builder = stitch::SubmapBuilder::new(&times, &raw, &involved, options.stitch.submap_half_s);
        let mut read = 0u64;
        scans.for_each_scan(&mut |ts, pose, points| {
            read += 1;
            if read % 256 == 0 {
                progress(stage("Closing loops: ICP submaps", 1, read, trajectory.len() as u64, format!("{} pairs over {} keyframes", pairs.len(), involved.len())));
                if cancel.load(Ordering::Relaxed) {
                    return Err(anyhow::anyhow!(Cancelled));
                }
            }
            builder.add(ts, pose, points);
            Ok(())
        })?;
        let submaps = builder.finish(options.stitch.icp_voxel_m);
        let information = closure_information(options);
        for (index, &(first, second)) in pairs.iter().enumerate() {
            if index % 32 == 0 {
                progress(stage("Closing loops: ICP stitching", 1, index as u64, pairs.len() as u64, format!("{accepted} accepted")));
                if cancel.load(Ordering::Relaxed) {
                    return Err(anyhow::anyhow!(Cancelled));
                }
            }
            let (Some(target), Some(source)) = (submaps.get(&first), submaps.get(&second)) else { continue };
            let guess = start_poses[first].inverse() * start_poses[second];
            let result = stitch::icp_point_to_plane(&source.points, target, &guess, options.stitch.icp_max_corr_m, stitch::ICP_MAX_ITERATIONS);
            let yank_m = (guess.inverse() * result.transform).translation.vector.norm();
            tried.push(ClosureRecord { from: "icp".into(), first_ts: times[first], second_ts: times[second], fitness: result.fitness, rmse_m: result.inlier_rmse, yank_m });
            if result.fitness >= options.stitch.icp_fitness_min && result.inlier_rmse <= options.stitch.icp_rmse_max_m {
                graph.between(first, second, result.transform, information, Some(options.stitch.icp_huber_delta));
                closures.push(ClosureRecord { from: "icp".into(), first_ts: times[first], second_ts: times[second], fitness: result.fitness, rmse_m: result.inlier_rmse, yank_m });
                accepted += 1;
            }
        }
    }
    report.notes.push(format!("ICP stitching: {all_candidates} revisit candidates, thinned to {} pairs, {accepted} accepted", pairs.len()));
    report.loops = closures.len();

    // the whole graph from the start
    progress(stage("Closing loops: solving", 2, 0, 1, format!("{} keyframes, {} closures", raw.len(), closures.len())));
    graph.optimize_sparse(options.stitch.lm_max_iterations.max(1), &|| cancel.load(Ordering::Relaxed));
    if cancel.load(Ordering::Relaxed) {
        return Err(anyhow::anyhow!(Cancelled));
    }
    let keyframes: Vec<Keyframe> = (0..raw.len()).map(|k| Keyframe { ts: times[k], raw: raw[k], corrected: graph.values[k] }).collect();
    report.keyframes = keyframes.len();
    report.max_shift_m = keyframes.iter().map(|k| (k.corrected * k.raw.inverse()).translation.vector.norm()).fold(0.0, f64::max);
    if !placed_glimpses.is_empty() {
        report.tag_spread_raw = spread(&placed_glimpses, &|_, world| world);
        report.tag_spread_corrected = spread(&placed_glimpses, &|ts, world| crate::correct::correction_at(&keyframes, ts) * world);
    }
    progress(stage("Closing loops: solving", 2, 1, 1, format!("largest correction {:.2} m", report.max_shift_m)));
    Ok(Outcome { keyframes, start, start_poses, closures, tried, report })
}

/// A loop someone placed by hand (TEMP, for a place the automatic closures miss): between the keyframes nearest two
/// times (s from the first scan), the second's pose in the first's frame given, or found by ICP of submaps `icp_half_s`
/// wide from where the start puts them. It joins the graph as a plain (not robust) between factor before the ICP
/// refinement, which then searches from the solution with it in.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase", default)]
pub struct ManualEdge {
    pub t_a_s: f64,
    pub t_b_s: f64,
    /// b in a's frame (sensor frames): x y z qx qy qz qw; None = ICP
    pub pose: Option<[f64; 7]>,
    pub icp_half_s: f64,
    pub sigma_m: f64,
    pub sigma_rad: f64,
    pub note: String,
}

#[allow(clippy::too_many_arguments)]
fn add_manual_edges(scans: &mut dyn ScanSource, graph: &mut Graph, trajectory: &[(f64, Iso)], times: &[f64], raw: &[Iso], start: &[Iso], options: &CorrectOptions, report: &mut SolveReport, cancel: &AtomicBool) -> Result<Vec<Iso>> {
    let t0 = trajectory.first().map_or(0.0, |p| p.0);
    let ends: Vec<(usize, usize)> = options.manual_edges.iter().map(|e| (nearest(times, t0 + e.t_a_s), nearest(times, t0 + e.t_b_s))).collect();
    // the ICP ones' submaps, each its own width
    let mut builders: Vec<Option<(HashSet<usize>, stitch::SubmapBuilder)>> = Vec::new();
    for (edge, (a, b)) in options.manual_edges.iter().zip(&ends) {
        builders.push(edge.pose.is_none().then(|| {
            let involved: HashSet<usize> = [*a, *b].into_iter().collect();
            let builder = stitch::SubmapBuilder::new(times, raw, &involved, edge.icp_half_s);
            (involved, builder)
        }));
    }
    if builders.iter().any(Option::is_some) {
        scans.for_each_scan(&mut |ts, pose, points| {
            if cancel.load(Ordering::Relaxed) {
                return Err(anyhow::anyhow!(Cancelled));
            }
            for (_, builder) in builders.iter_mut().flatten() {
                builder.add(ts, pose, points);
            }
            Ok(())
        })?;
    }
    for ((edge, (a, b)), builder) in options.manual_edges.iter().zip(&ends).zip(builders) {
        let measured = match (edge.pose, builder) {
            (Some(p), _) => crate::tf::iso([p[0], p[1], p[2]], [p[3], p[4], p[5], p[6]]),
            (None, Some((_, builder))) => {
                let submaps = builder.finish(options.stitch.icp_voxel_m);
                let (Some(target), Some(source)) = (submaps.get(a), submaps.get(b)) else { bail!("manual edge {:.1} s / {:.1} s: no scans for its submaps", edge.t_a_s, edge.t_b_s) };
                let guess = start[*a].inverse() * start[*b];
                let result = stitch::icp_point_to_plane(&source.points, target, &guess, options.stitch.icp_max_corr_m, stitch::ICP_MAX_ITERATIONS);
                report.notes.push(format!(
                    "manual edge {:.1} s / {:.1} s ({}): ICP of ±{} s submaps, fitness {:.2}, RMSE {:.3} m, moved {:.2} m from the start",
                    edge.t_a_s, edge.t_b_s, edge.note, edge.icp_half_s, result.fitness, result.inlier_rmse, (guess.inverse() * result.transform).translation.vector.norm()
                ));
                result.transform
            }
            (None, None) => unreachable!(),
        };
        let (r, t) = (edge.sigma_rad.max(1e-6).powi(2), edge.sigma_m.max(1e-6).powi(2));
        graph.between(*a, *b, measured, diagonal([r, r, r, t, t, t]), None);
    }
    graph.optimize_sparse(options.stitch.lm_max_iterations.max(1), &|| cancel.load(Ordering::Relaxed));
    report.notes.push(format!("{} manual edge(s) (TEMP) in the graph before the ICP refinement", options.manual_edges.len()));
    Ok(graph.values[..raw.len()].to_vec())
}

/// icp_stitch's ICP closure noise: rotation and translation variances, made robust by the caller (Huber).
fn closure_information(options: &CorrectOptions) -> Matrix6<f64> {
    let s = &options.stitch;
    Matrix6::from_diagonal(&Vector6::new(1.0 / s.icp_rot_var, 1.0 / s.icp_rot_var, 1.0 / s.icp_rot_var, 1.0 / s.icp_trans_var, 1.0 / s.icp_trans_var, 1.0 / s.icp_trans_var))
}

/// Mean over revisited tags (visits split by `tag_spread`'s 20 s) of the spread of their per-visit world positions.
fn spread(glimpses: &[(i64, f64, Iso)], place: &dyn Fn(f64, Iso) -> Iso) -> Option<f64> {
    let mut by_marker: BTreeMap<i64, Vec<(f64, Vector3<f64>)>> = BTreeMap::new();
    for (marker, ts, world) in glimpses {
        by_marker.entry(*marker).or_default().push((*ts, place(*ts, *world).translation.vector));
    }
    let mut spreads = Vec::new();
    for (_, mut list) in by_marker {
        list.sort_by(|a, b| a.0.total_cmp(&b.0));
        let mut visits: Vec<Vec<Vector3<f64>>> = Vec::new();
        let mut last = f64::NEG_INFINITY;
        for (ts, position) in list {
            if ts - last > 20.0 {
                visits.push(Vec::new());
            }
            visits.last_mut().unwrap().push(position);
            last = ts;
        }
        if visits.len() < 2 {
            continue;
        }
        let centers: Vec<Vector3<f64>> = visits.iter().map(|v| v.iter().sum::<Vector3<f64>>() / v.len() as f64).collect();
        let mean = centers.iter().sum::<Vector3<f64>>() / centers.len() as f64;
        spreads.push((centers.iter().map(|c| (c - mean).norm_squared()).sum::<f64>() / centers.len() as f64).sqrt());
    }
    (!spreads.is_empty()).then(|| spreads.iter().sum::<f64>() / spreads.len() as f64)
}

/// A recording's scans for the plan (correct::for_each_scan): placed by tf, in the sensor frame.
pub struct RecordingScans<'a> {
    pub recording: &'a dimos_recording::Recording,
    pub tree: &'a crate::tf::TfTree,
    pub plan: &'a crate::correct::Plan,
    pub options: &'a CorrectOptions,
    pub cancel: &'a AtomicBool,
}

impl ScanSource for RecordingScans<'_> {
    fn for_each_scan(&mut self, each: &mut dyn FnMut(f64, &Iso, &[[f32; 3]]) -> Result<()>) -> Result<()> {
        crate::correct::for_each_scan(self.recording, self.tree, self.plan, self.options, &mut |_, _| {}, self.cancel, |scan| each(scan.ts, &scan.pose, &scan.points))?;
        Ok(())
    }
}

/// The Map Editor's tf step with the pipeline: the plan's scans, and the tags (raw glimpses + their camera frame) placed
/// on the sensor through tf.
pub fn correct_recording(recording: &dimos_recording::Recording, tree: &crate::tf::TfTree, plan: &crate::correct::Plan, options: &CorrectOptions, tags: Option<(&[Detection], &str)>, progress: &mut dyn FnMut(Progress), cancel: &AtomicBool) -> Result<Outcome> {
    let mut glimpses = Vec::new();
    let mut unplaced = 0;
    if let Some((detections, camera_frame)) = tags {
        for detection in detections {
            let mount = tree.lookup(&plan.sensor_frame, camera_frame, detection.ts, options.tf_tolerance).or_else(|| tree.lookup(&plan.sensor_frame, camera_frame, detection.ts, f64::INFINITY));
            match mount {
                Some(sensor_camera) => glimpses.push(TagGlimpse { detection: detection.clone(), sensor_camera }),
                None => unplaced += 1,
            }
        }
    }
    let mut scans = RecordingScans { recording, tree, plan, options, cancel };
    let mut outcome = close_loops(&mut scans, &glimpses, &[], options, progress, cancel)?;
    if unplaced > 0 {
        outcome.report.notes.push(format!("{unplaced} tag glimpses couldn't be placed (no tf from the camera to {})", plan.sensor_frame));
    }
    Ok(outcome)
}

#[cfg(test)]
mod tests {
    use super::*;
    use nalgebra::Translation3;

    fn glimpse(marker: i64, ts: f64) -> TagGlimpse {
        TagGlimpse {
            detection: Detection { ts, marker_id: marker, t_cam_marker: [0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 1.0], sharpness: 200.0, reproj_px: 0.5, tag_px: 60.0, distance_m: 1.0, view_angle_deg: 0.0, lin_speed: 0.2, ang_speed: 5.0, observations: 1 },
            sensor_camera: Iso::identity(),
        }
    }

    #[test]
    fn a_revisited_tag_starts_from_the_tags() {
        // tag 3 seen for 10 s, left, and seen again 120 s later
        let glimpses: Vec<TagGlimpse> = (0..10).map(|i| glimpse(3, i as f64)).chain((0..5).map(|i| glimpse(3, 130.0 + i as f64))).collect();
        let usable = usable_glimpses(&glimpses, &CorrectOptions::default());
        let choice = choose_start(&usable, 60.0);
        assert_eq!(choice.kind, StartKind::Tags, "{choice:?}");
        assert!(choice.reason.contains("tag 3"), "{}", choice.reason);
    }

    #[test]
    fn tags_seen_on_one_visit_or_none_start_from_gsc() {
        assert_eq!(choose_start(&[], 60.0).kind, StartKind::Gsc);
        // glimpsed for 100 s straight (walking past slowly) is one visit, not a revisit
        let continuous: Vec<TagGlimpse> = (0..100).map(|i| glimpse(1, i as f64)).collect();
        let choice = choose_start(&usable_glimpses(&continuous, &CorrectOptions::default()), 60.0);
        assert_eq!(choice.kind, StartKind::Gsc, "{choice:?}");
        // two tags each seen twice, but only 40 s apart
        let near: Vec<TagGlimpse> = [glimpse(1, 0.0), glimpse(1, 40.0), glimpse(2, 5.0), glimpse(2, 30.0)].to_vec();
        assert_eq!(choose_start(&usable_glimpses(&near, &CorrectOptions::default()), 60.0).kind, StartKind::Gsc);
        // a revisit whose glimpses all fail the gates (blurred) does not count
        let blurred: Vec<TagGlimpse> = [glimpse(1, 0.0), glimpse(1, 200.0)].into_iter().map(|mut g| { g.detection.sharpness = 1.0; g }).collect();
        assert_eq!(choose_start(&usable_glimpses(&blurred, &CorrectOptions::default()), 60.0).kind, StartKind::Gsc);
    }

    #[test]
    fn a_level_sensor_needs_no_level_mount() {
        let trajectory: Vec<(f64, Iso)> = (0..10).map(|i| (i as f64, Iso::from_parts(Translation3::new(i as f64, 0.0, 0.0), UnitQuaternion::from_euler_angles(0.0, 0.0, i as f64 * 0.3)))).collect();
        assert!(level_mount(&trajectory).rotation.angle() < 1e-9);
        // a sensor pitched 25 degrees: the mount's z is world up in the sensor frame
        let tilt = UnitQuaternion::from_euler_angles(0.0, 25f64.to_radians(), 0.0);
        let tilted: Vec<(f64, Iso)> = trajectory.iter().map(|(t, p)| (*t, Iso::from_parts(p.translation, p.rotation * tilt))).collect();
        let mount = level_mount(&tilted);
        for (_, pose) in &tilted {
            assert!(((pose * mount).rotation * Vector3::z() - Vector3::z()).norm() < 1e-6);
        }
    }

    /// A box room (walls, floor, pillars) the synthetic scans see from wherever the rig is.
    fn room() -> Vec<[f64; 3]> {
        let mut points = Vec::new();
        let step = 0.1;
        let (w, d, h) = (16.0, 12.0, 3.0);
        let mut x = 0.0;
        while x <= w {
            let mut z = 0.0;
            while z <= h {
                points.push([x, 0.0, z]);
                points.push([x, d, z]);
                z += step;
            }
            let mut y = 0.0;
            while y <= d {
                points.push([x, y, 0.0]);
                y += step * 2.0;
            }
            x += step;
        }
        let mut y = 0.0;
        while y <= d {
            let mut z = 0.0;
            while z <= h {
                points.push([0.0, y, z]);
                points.push([w, y, z]);
                z += step;
            }
            y += step;
        }
        // pillars break the room's symmetry so ICP has one answer
        for (px, py, size) in [(4.0, 3.0, 0.6), (11.0, 8.5, 1.0), (8.0, 4.5, 0.4)] {
            let mut z = 0.0;
            while z <= h {
                let mut s = 0.0;
                while s <= size {
                    points.push([px + s, py, z]);
                    points.push([px + s, py + size, z]);
                    points.push([px, py + s, z]);
                    points.push([px + size, py + s, z]);
                    s += step;
                }
                z += step;
            }
        }
        points
    }

    struct Synthetic {
        scans: Vec<(f64, Iso, Vec<[f32; 3]>)>,
    }

    impl ScanSource for Synthetic {
        fn for_each_scan(&mut self, each: &mut dyn FnMut(f64, &Iso, &[[f32; 3]]) -> Result<()>) -> Result<()> {
            for (ts, pose, points) in &self.scans {
                each(*ts, pose, points)?;
            }
            Ok(())
        }
    }

    /// Two laps of a rectangle around the room's middle at 0.5 m/s (a lap takes longer than the revisit gap): the
    /// true poses, and scans of the room placed by odometry drifting in yaw.
    fn drifting_walk() -> (Vec<(f64, Iso)>, Vec<(f64, Iso)>, Vec<(f64, Iso, Vec<[f32; 3]>)>) {
        let world = room();
        let corners: [[f64; 2]; 4] = [[3.0, 2.0], [13.0, 2.0], [13.0, 10.0], [3.0, 10.0]];
        let mut truth = Vec::new();
        let (speed, rate) = (0.5, 10.0);
        let mut t = 0.0;
        for _lap in 0..2 {
            for leg in 0..4 {
                let (a, b) = (corners[leg], corners[(leg + 1) % 4]);
                let length = ((b[0] - a[0]).powi(2) + (b[1] - a[1]).powi(2)).sqrt();
                let yaw = (b[1] - a[1]).atan2(b[0] - a[0]);
                let steps = (length / speed * rate) as usize;
                for s in 0..steps {
                    let f = s as f64 / steps as f64;
                    truth.push((t, Iso::from_parts(Translation3::new(a[0] + (b[0] - a[0]) * f, a[1] + (b[1] - a[1]) * f, 1.0), UnitQuaternion::from_euler_angles(0.0, 0.0, yaw))));
                    t += 1.0 / rate;
                }
            }
        }
        let bias = Iso::from_parts(Translation3::identity(), UnitQuaternion::from_euler_angles(0.0, 0.0, 0.0003));
        let mut odometry = vec![truth[0]];
        for k in 1..truth.len() {
            let last = *odometry.last().unwrap();
            odometry.push((truth[k].0, last.1 * (truth[k - 1].1.inverse() * truth[k].1) * bias));
        }
        let scans = truth
            .iter()
            .zip(&odometry)
            .step_by(4)
            .map(|((ts, pose), (_, raw))| {
                let local: Vec<[f32; 3]> = world
                    .iter()
                    .filter_map(|p| {
                        let q = pose.inverse() * nalgebra::Point3::new(p[0], p[1], p[2]);
                        (q.coords.norm() < 8.0).then(|| [q.x as f32, q.y as f32, q.z as f32])
                    })
                    .collect();
                (*ts, *raw, local)
            })
            .collect();
        (truth, odometry, scans)
    }

    fn worst_error(keyframes: &[Keyframe], truth: &[(f64, Iso)]) -> f64 {
        keyframes
            .iter()
            .map(|k| {
                let true_pose = truth[truth.partition_point(|(t, _)| *t < k.ts - 1e-9).min(truth.len() - 1)].1;
                (k.corrected.translation.vector - true_pose.translation.vector).norm()
            })
            .fold(0.0, f64::max)
    }

    /// Without tags the start is GSC (in process), and the refinement still closes the drifting loop.
    #[test]
    fn without_tags_gsc_starts_and_icp_closes_a_drifting_loop() {
        let (truth, odometry, scans) = drifting_walk();
        let end_error_before = (odometry.last().unwrap().1.translation.vector - truth.last().unwrap().1.translation.vector).norm();
        let mut source = Synthetic { scans };
        let outcome = close_loops(&mut source, &[], &[], &CorrectOptions::default(), &mut |_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(outcome.start.kind, StartKind::Gsc, "{:?}", outcome.start);
        assert!(outcome.report.notes.iter().any(|n| n.starts_with("GSC: ")), "{:?}", outcome.report.notes);
        let worst = worst_error(&outcome.keyframes, &truth);
        assert!(end_error_before > 1.0 && worst < end_error_before / 4.0, "end error before {end_error_before:.2} m, worst corrected {worst:.2} m; {:?}", outcome.report.notes);
    }

    /// The tag on a wall near the start is seen on the first lap and again on the second, so the tags are the start,
    /// and the ICP refinement pulls the second lap onto the first.
    #[test]
    fn a_revisited_tag_and_icp_close_a_drifting_loop() {
        let (truth, odometry, scans) = drifting_walk();
        let end_error_before = (odometry.last().unwrap().1.translation.vector - truth.last().unwrap().1.translation.vector).norm();
        // a tag at (3, 0, 1.2) on the south wall, facing the start; glimpsed whenever the rig is near the first corner
        let tag_world = Iso::from_parts(Translation3::new(3.5, 0.0, 1.2), UnitQuaternion::from_euler_angles(-std::f64::consts::FRAC_PI_2, 0.0, 0.0));
        let mut glimpses = Vec::new();
        for ((ts, pose), _) in truth.iter().zip(&odometry) {
            if (pose.translation.vector - Vector3::new(3.0, 2.0, 1.0)).norm() < 1.0 {
                let camera_tag = pose.inverse() * tag_world;
                let (translation, rotation) = crate::tf::parts(&camera_tag);
                let mut g = glimpse(5, *ts);
                g.detection.t_cam_marker = [translation[0], translation[1], translation[2], rotation[0], rotation[1], rotation[2], rotation[3]];
                g.detection.distance_m = translation.iter().map(|v| v * v).sum::<f64>().sqrt();
                glimpses.push(g);
            }
        }
        let mut options = CorrectOptions::default();
        // the gates' view angle reads the synthetic tag pose; this test is about the pipeline, not the gates
        options.gates = crate::apriltag::GlimpseGates { max_view_angle_deg: 90.0, max_distance_m: 10.0, ..Default::default() };
        let mut source = Synthetic { scans };
        let outcome = close_loops(&mut source, &glimpses, &[], &options, &mut |_| {}, &AtomicBool::new(false)).unwrap();
        assert_eq!(outcome.start.kind, StartKind::Tags, "{:?}", outcome.start);
        assert!(outcome.report.tag_factors > 2);
        assert!(outcome.closures.iter().any(|c| c.from == "icp"), "{:?}", outcome.report.notes);
        let worst = worst_error(&outcome.keyframes, &truth);
        assert!(end_error_before > 1.0 && worst < end_error_before / 4.0, "end error before {end_error_before:.2} m, worst corrected {worst:.2} m; {:?}", outcome.report.notes);
    }
}
