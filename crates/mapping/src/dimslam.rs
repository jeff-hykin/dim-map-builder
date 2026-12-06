//! dimSLAM over a recording's lidar (every lidar on its stream, e.g. the M20's front + rear) and one IMU:
//! dimSLAM's filter (`dim_slam::DimSlamCore`, lidar + IMU only), fed the recording's own messages, writes back in place
//! the way lite_record's post_process does:
//! - the body's poses (the root of the lidars' static tree, `base_link` here) as nav_msgs.Odometry on
//!   `/dimslam_odometry`,
//! - `odom → <root>` on the tf when nothing moved the lidar yet (a recording with its own odometry keeps its tf),
//! - in an .mcap, dimSLAM's own deskewed scans (each in its lidar's frame at the scan's end) on `/dimslam_lidar`, its
//!   channel naming the raw lidar in `derived_from` so the map build and the premap take it instead.
//!
//! It runs on a recording with no odometry (Generate step 0), and before the premap whenever the lidar's points carry
//! their own times (their sweep is deskewed whatever odometry the recording has).
//! Everything written is on the log clock (the lidar's header stamps moved by `clock::offset`), like the tf it joins.
//! The IMU's accelerations go in as m/s²: m/s² (dimos, most drivers) is told from g (Livox's ROS driver) by their norm.
//! The IMU is placed by tf by its frame, as the stack's dimSLAM places it (stamped with its lidar's frame: at that lidar).
//! A stream carrying several IMUs (one per Airy) drives the filter with the one whose gyro reads nearest zero.
use crate::build::{Cancelled, Progress};
use crate::tf::{iso, parts, Iso, TfTree};
use anyhow::{bail, Context, Result};
use dim_slam::nalgebra as slam_na;
use dim_slam::{DeskewConfig, DeskewFrame, DimSlamCore, DimSlamCoreConfig, ImuConfig, ImuSample, LidarConfig, LidarScan};
use dimos_recording::lcm::{self, Header, Odometry, Pose, PointCloud2};
use dimos_recording::mcap_io::{DERIVED_FROM_KEY, GENERATION_KEY, LCM_TYPE_KEY};
use dimos_recording::{Format, Kind, Recording, StreamInfo};
use serde::Serialize;
use std::collections::BTreeMap;
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

pub const ODOM_FRAME: &str = "odom";
/// the odometry and the deskewed scans, named for the estimator that made them
pub const ODOMETRY_TOPIC: &str = "/dimslam_odometry";
pub const CLOUD_TOPIC: &str = "/dimslam_lidar";
const GRAVITY: f64 = 9.80665;
/// an IMU whose accelerations average more than this is in m/s² (gravity alone is 1 g = 9.8 m/s²)
const METRES_PER_SECOND_SQUARED_ABOVE: f64 = 4.0;
/// IMU samples averaged to tell the units
const UNIT_SAMPLES: usize = 200;

/// dimSLAM's settings here: its defaults for one IMU and one lidar, whose frames `estimate` fills in.
pub fn config() -> DimSlamCoreConfig {
    DimSlamCoreConfig { imus: vec![ImuConfig::default()], lidars: vec![LidarConfig::default()], ..Default::default() }
}

pub const STAGE: &str = "dimSLAM: estimating odometry";

/// The lidar and IMU streams dimSLAM runs on.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Inputs {
    pub lidar: String,
    pub imu: String,
}

fn is_imu(stream: &StreamInfo) -> bool {
    stream.type_name.replace("/msg/", ".").replace('/', ".") == lcm::IMU_TYPE
}

/// The lidar and IMU dimSLAM would run on, or None: the recording has odometry already, no IMU, or no lidar (a
/// cloud stream of scans, not a map or a corrected copy). The IMU is the one under the lidar's topic prefix, else the
/// only IMU there is; the lidar the one with the most messages. `has_messages` in place of the counts (opening a .db
/// doesn't count its rows).
pub fn inputs(streams: &[StreamInfo], has_messages: impl Fn(&StreamInfo) -> bool) -> Option<Inputs> {
    if streams.iter().any(|s| s.kind == Kind::Odometry && has_messages(s)) {
        return None;
    }
    deskew_inputs(streams, has_messages)
}

/// The lidar and IMU dimSLAM would run on whatever odometry the recording has (to deskew the lidar's scans and pose
/// them by its own trajectory), or None: no IMU or no lidar, as `inputs`.
pub fn deskew_inputs(streams: &[StreamInfo], has_messages: impl Fn(&StreamInfo) -> bool) -> Option<Inputs> {
    let prefix = |name: &str| name.rsplit_once('/').map_or(String::new(), |(prefix, _)| prefix.to_string());
    let mut lidars: Vec<&StreamInfo> = streams.iter().filter(|s| s.kind == Kind::Cloud && s.derived_from.is_none() && !crate::frames::map_like(&s.name) && has_messages(s)).collect();
    lidars.sort_by_key(|s| std::cmp::Reverse(s.count));
    let imus: Vec<&StreamInfo> = streams.iter().filter(|s| is_imu(s) && has_messages(s)).collect();
    let paired = lidars.iter().find_map(|lidar| imus.iter().find(|imu| prefix(&imu.name) == prefix(&lidar.name)).map(|imu| (*lidar, *imu)));
    let (lidar, imu) = match paired {
        Some(pair) => pair,
        None if imus.len() == 1 => (*lidars.first()?, imus[0]),
        None => return None,
    };
    Some(Inputs { lidar: lidar.name.clone(), imu: imu.name.clone() })
}

/// Whether tf moves `lidar_frame` already (an edge on its way to its root isn't static): dimSLAM isn't needed then.
pub fn moved_by_tf(tree: &TfTree, lidar_frame: &str) -> bool {
    let edges = tree.edges();
    let mut at = lidar_frame.trim_start_matches('/').to_string();
    for _ in 0..edges.len() {
        let Some(edge) = edges.iter().filter(|e| e.child == at).max_by_key(|e| e.samples) else { return false };
        if !edge.fixed {
            return true;
        }
        at = edge.parent.clone();
    }
    false
}

/// The top of the static tree `frame` hangs from (following parents while their edge is static): the body the
/// lidars are mounted on (`base_link`), not the world a recorded odometry moves it in. `frame` itself with no tf.
pub fn static_root(tree: &TfTree, frame: &str) -> String {
    let edges = tree.edges();
    let mut at = frame.trim_start_matches('/').to_string();
    for _ in 0..edges.len() {
        match edges.iter().filter(|e| e.child == at).max_by_key(|e| e.samples) {
            Some(edge) if edge.fixed => at = edge.parent.clone(),
            _ => break,
        }
    }
    at
}

/// The fastest the body moved, m/s: over each full round of the lidars (one scan of each), so two lidars' scans a
/// millisecond apart don't make a speed out of their poses' noise.
fn max_speed(poses: &[(f64, Iso)], lidars: usize) -> f64 {
    let k = lidars.max(1);
    poses.iter().zip(poses.iter().skip(k)).filter(|(a, b)| b.0 > a.0).map(|(a, b)| (b.1.translation.vector - a.1.translation.vector).norm() / (b.0 - a.0)).fold(0.0, f64::max)
}

/// What dimSLAM made of the recording.
pub struct Estimate {
    pub inputs: Inputs,
    /// every lidar on the stream (a stream can carry several, e.g. the M20's front + rear), in first-seen order
    pub lidar_frames: Vec<String>,
    pub imu_frame: String,
    /// the body dimSLAM estimates: the root of the lidars' static tree (the lidar itself with no tf)
    pub body_frame: String,
    /// body ← imu
    pub imu_mount: Iso,
    /// from tf (else at the first lidar: tf has no frame for it)
    pub imu_mount_from_tf: bool,
    /// the IMU's accelerations were in m/s² (else g)
    pub acc_in_ms2: bool,
    /// the lidar's points carry their own times (else its scans are written as they are, not motion-compensated)
    pub point_times: bool,
    /// added to the lidar's header stamps to put them on the log clock
    pub clock_offset: f64,
    /// the body's pose in odom, one per scan at its end, on the lidar's clock
    pub poses: Vec<(f64, Iso)>,
    pub scans: usize,
    pub path_length: f64,
    /// the fastest the estimate moved between two scans, m/s (a lost estimate runs off at tens)
    pub max_speed: f64,
}

impl Estimate {
    pub fn notes(&self) -> Vec<String> {
        let [x, y, z] = parts(&self.imu_mount).0;
        let mut notes = vec![
            format!(
                "dimSLAM: {} poses of {} from {} scans of {} ({}) + {}, {:.1} m of path, start to end {:.2} m",
                self.poses.len(),
                self.body_frame,
                self.scans,
                self.inputs.lidar,
                self.lidar_frames.join(", "),
                self.inputs.imu,
                self.path_length,
                self.start_to_end()
            ),
            format!(
                "dimSLAM: IMU {} in {}, at ({:.3}, {:.3}, {:.3}) m in {} {}",
                self.imu_frame,
                if self.acc_in_ms2 { "m/s²" } else { "g" },
                x,
                y,
                z,
                self.body_frame,
                if self.imu_mount_from_tf { "from tf" } else { "(at the first lidar: tf has no frame for it)" }
            ),
        ];
        if !self.point_times {
            notes.push(format!("dimSLAM: {}'s points carry no times: its scans are written at each pose as they are, not motion-compensated", self.inputs.lidar));
        }
        if self.max_speed > 5.0 {
            notes.push(format!("warning: dimSLAM's estimate moved at {:.0} m/s at its fastest: it may have lost track", self.max_speed));
        }
        notes
    }

    pub fn start_to_end(&self) -> f64 {
        match (self.poses.first(), self.poses.last()) {
            (Some(a), Some(b)) => (b.1.translation.vector - a.1.translation.vector).norm(),
            _ => 0.0,
        }
    }
}

/// A PointCloud2 field read as f64, by its datatype.
fn field_reader(cloud: &PointCloud2, name: &str) -> Option<(usize, u8)> {
    let field = cloud.fields.iter().find(|f| f.name == name)?;
    let size = match field.datatype {
        1 | 2 => 1,
        3 | 4 => 2,
        5..=7 => 4,
        8 => 8,
        _ => return None,
    };
    (field.offset as usize + size <= cloud.point_step as usize).then_some((field.offset as usize, field.datatype))
}

fn read(point: &[u8], (offset, datatype): (usize, u8)) -> f64 {
    let b = &point[offset..];
    match datatype {
        1 => b[0] as i8 as f64,
        2 => b[0] as f64,
        3 => i16::from_le_bytes([b[0], b[1]]) as f64,
        4 => u16::from_le_bytes([b[0], b[1]]) as f64,
        5 => i32::from_le_bytes(b[..4].try_into().unwrap()) as f64,
        6 => u32::from_le_bytes(b[..4].try_into().unwrap()) as f64,
        7 => f32::from_le_bytes(b[..4].try_into().unwrap()) as f64,
        _ => f64::from_le_bytes(b[..8].try_into().unwrap()),
    }
}

/// A header's stamp in ns.
fn stamp_ns(header: &Header) -> i64 {
    header.stamp_sec as i64 * 1_000_000_000 + header.stamp_nsec as i64
}

/// A scan as dimSLAM's: each point's time after the header stamp from `offset_time` (ns, Livox), `timestamp`
/// (absolute, s or ns: Livox's ROS driver) or `time` / `t` (relative: s as a float, ns as an integer), no times when
/// it has none of those (every point at the stamp); Livox's `tag` and the intensity (or reflectivity) as they are.
pub fn lidar_scan(cloud: &PointCloud2, frame_id: &str) -> Result<LidarScan> {
    if cloud.is_bigendian {
        bail!("big-endian clouds aren't supported");
    }
    let (x, y, z) = match (field_reader(cloud, "x"), field_reader(cloud, "y"), field_reader(cloud, "z")) {
        (Some(x), Some(y), Some(z)) => (x, y, z),
        _ => bail!("the cloud has no x, y, z"),
    };
    let stamp = cloud.header.ts();
    let offset_ns: Option<Box<dyn Fn(&[u8]) -> f64>> = if let Some(f) = field_reader(cloud, "offset_time") {
        Some(Box::new(move |p| read(p, f)))
    } else if let Some(f) = field_reader(cloud, "timestamp") {
        Some(Box::new(move |p| {
            let v = read(p, f);
            // seconds or nanoseconds: whichever is nearer the header stamp
            if (v - stamp).abs() < (v - stamp * 1e9).abs() { (v - stamp) * 1e9 } else { v - stamp * 1e9 }
        }))
    } else if let Some(f) = field_reader(cloud, "time").or_else(|| field_reader(cloud, "t")) {
        let float = matches!(f.1, 7 | 8);
        Some(Box::new(move |p| if float { read(p, f) * 1e9 } else { read(p, f) }))
    } else {
        None
    };
    let intensity = field_reader(cloud, "intensity").or_else(|| field_reader(cloud, "reflectivity"));
    let tag = field_reader(cloud, "tag");
    let step = cloud.point_step as usize;
    let n = (cloud.width * cloud.height) as usize;
    if step == 0 || cloud.data.len() < n * step {
        bail!("the cloud has {} bytes for {n} points of {step}", cloud.data.len());
    }
    let points = cloud.data.chunks_exact(step).take(n);
    Ok(LidarScan {
        timestamp_ns: stamp_ns(&cloud.header),
        frame_id: frame_id.to_string(),
        points: points.clone().map(|p| [read(p, x) as f32, read(p, y) as f32, read(p, z) as f32]).collect(),
        offsets_ns: offset_ns.map_or_else(Vec::new, |offset| points.clone().map(|p| offset(p).clamp(0.0, u32::MAX as f64) as u32).collect()),
        tags: tag.map_or_else(Vec::new, |f| points.clone().map(|p| read(p, f) as u8).collect()),
        intensities: intensity.map_or_else(Vec::new, |f| points.clone().map(|p| read(p, f) as f32).collect()),
    })
}

/// The first message's header frame on `stream`, and up to `count` decoded messages of it.
fn first_messages<T>(recording: &Recording, stream: &str, count: usize, decode: impl Fn(&str, &[u8]) -> Result<T>) -> Result<Vec<(f64, T)>> {
    let mut found = Vec::new();
    recording.for_each_payload_of(&[stream], None, |_, ts, encoding, payload| {
        if let Ok(message) = decode(encoding, payload) {
            found.push((ts, message));
        }
        Ok(found.len() < count)
    })?;
    Ok(found)
}

fn to_slam(pose: &Iso) -> slam_na::Isometry3<f64> {
    let ([x, y, z], [i, j, k, w]) = parts(pose);
    slam_na::Isometry3::from_parts(slam_na::Translation3::new(x, y, z), slam_na::UnitQuaternion::from_quaternion(slam_na::Quaternion::new(w, i, j, k)))
}

fn from_slam(pose: &slam_na::Isometry3<f64>) -> Iso {
    let (t, q) = (pose.translation.vector, pose.rotation);
    iso([t.x, t.y, t.z], [q.i, q.j, q.k, q.w])
}

/// The scans' frames in first-seen order (from the first `count` scans) and whether their points carry times.
fn lidar_frames(recording: &Recording, stream: &str, count: usize) -> Result<(Vec<String>, bool)> {
    let head = first_messages(recording, stream, count, dimos_recording::decode_point_cloud2)?;
    let (_, first) = head.first().with_context(|| format!("no readable scan on {stream}"))?;
    let point_times = lidar_scan(first, "").map(|scan| !scan.offsets_ns.is_empty()).unwrap_or(false);
    let mut frames: Vec<String> = Vec::new();
    for (_, cloud) in &head {
        let frame = cloud.header.frame_id.trim_start_matches('/');
        let frame = if frame.is_empty() { "lidar" } else { frame };
        if !frames.iter().any(|f| f == frame) {
            frames.push(frame.to_string());
        }
    }
    Ok((frames, point_times))
}

/// Whether the lidar stream's points carry their own times (dimSLAM can deskew its scans).
pub fn has_point_times(recording: &Recording, stream: &str) -> Result<bool> {
    Ok(lidar_frames(recording, stream, 1)?.1)
}

/// The IMU dimSLAM drives the filter with when the stream carries several (the M20's two Airys each send theirs on
/// one stream): the one whose gyro reads nearest zero over its first samples (the least bias), samples in arrival order.
fn pick_imu(head: &[(f64, dimos_recording::lcm::Imu)]) -> Option<String> {
    let mut gyro: BTreeMap<String, (f64, usize, usize)> = BTreeMap::new();
    for (order, (_, imu)) in head.iter().enumerate() {
        let frame = imu.header.frame_id.trim_start_matches('/').to_string();
        let entry = gyro.entry(frame).or_insert((0.0, 0, order));
        entry.0 += imu.angular_velocity.iter().map(|w| w * w).sum::<f64>().sqrt();
        entry.1 += 1;
    }
    gyro.into_iter().min_by(|a, b| (a.1 .0 / a.1 .1 as f64).total_cmp(&(b.1 .0 / b.1 .1 as f64)).then(a.1 .2.cmp(&b.1 .2))).map(|(frame, _)| frame)
}

/// Runs dimSLAM over `inputs` (one read of the recording), every lidar on the stream and one IMU, reporting progress;
/// `spool`, when given, collects dimSLAM's own deskewed scans (each in its lidar's frame at the scan's end, on the
/// lidar's clock) for `write`.
pub fn estimate(recording: &Recording, tree: &TfTree, inputs: &Inputs, config: &DimSlamCoreConfig, spool: Option<&Path>, report: &mut dyn FnMut(Progress), cancel: &AtomicBool) -> Result<Estimate> {
    let (lidar_frames, point_times) = lidar_frames(recording, &inputs.lidar, 64)?;
    let imu_head = first_messages(recording, &inputs.imu, UNIT_SAMPLES * 4, dimos_recording::decode_imu)?;
    let imu_frame = pick_imu(&imu_head).with_context(|| format!("no readable message on {}", inputs.imu))?;
    let own: Vec<&dimos_recording::lcm::Imu> = imu_head.iter().map(|(_, m)| m).filter(|m| m.header.frame_id.trim_start_matches('/') == imu_frame).collect();
    let norm = own.iter().map(|m| m.linear_acceleration.iter().map(|a| a * a).sum::<f64>().sqrt()).sum::<f64>() / own.len().max(1) as f64;
    let acc_in_ms2 = norm > METRES_PER_SECOND_SQUARED_ABOVE;
    let to_ms2 = if acc_in_ms2 { 1.0 } else { GRAVITY };

    // the body: the root of the lidars' static tree; every lidar placed in it by tf
    let first_lidar = lidar_frames[0].clone();
    let body_frame = static_root(tree, &first_lidar);
    let at = |frame: &str| -> Option<Iso> { if frame == body_frame { Some(Iso::identity()) } else { tree.lookup(&body_frame, frame, 0.0, f64::INFINITY) } };
    let mut in_body: BTreeMap<String, Iso> = BTreeMap::new();
    for frame in &lidar_frames {
        let mount = at(frame).with_context(|| format!("{} has scans in {frame} and tf doesn't connect it to {body_frame} (where {first_lidar} is)", inputs.lidar))?;
        in_body.insert(frame.clone(), mount);
    }
    // the IMU where tf puts its frame, as the stack's dimSLAM does (stamped with a lidar's frame: at that lidar); a frame
    // tf doesn't have (or none) is taken to be the first lidar's
    let (imu_mount, imu_mount_from_tf) = match at(&imu_frame).filter(|_| !imu_frame.is_empty()) {
        Some(mount) => (mount, true),
        None => (in_body[&first_lidar], false),
    };
    // the filter's own name for it: a lidar and an IMU stamped with one frame are still two sensors
    let slam_imu = if imu_frame.is_empty() || lidar_frames.contains(&imu_frame) { format!("{}_imu", if imu_frame.is_empty() { &first_lidar } else { &imu_frame }) } else { imu_frame.clone() };
    in_body.insert(slam_imu.clone(), imu_mount);
    in_body.insert(body_frame.clone(), Iso::identity());

    let mut config = config.clone();
    config.odom_frame_id = ODOM_FRAME.to_string();
    config.output_frame_id = body_frame.clone();
    let imu_config = config.imus.first().cloned().unwrap_or_default();
    config.imus = vec![ImuConfig { frame_id: slam_imu.clone(), ..imu_config }];
    let lidar_config = config.lidars.first().cloned().unwrap_or_default();
    config.lidars = lidar_frames.iter().map(|frame| LidarConfig { frame_id: frame.clone(), ..lidar_config.clone() }).collect();
    config.deskew = DeskewConfig { enabled: spool.is_some(), frame: DeskewFrame::Lidar, voxel: 0.0 };
    let mut slam = DimSlamCore::new(config).map_err(|e| anyhow::anyhow!("dimSLAM's config: {e}"))?;
    // tf as the filter asks it, between any two of the body, the lidars and the IMU
    let mount = |parent: &str, child: &str| -> Option<slam_na::Isometry3<f64>> { Some(to_slam(&(in_body.get(parent)?.inverse() * in_body.get(child)?))) };

    let mut spool = spool.map(|path| std::fs::File::create(path).map(BufWriter::new)).transpose().context("the deskewed scans' spool")?;
    let mut poses: Vec<(f64, Iso)> = Vec::new();
    let mut offsets: Vec<(f64, f64)> = Vec::new();
    let mut scans = 0usize;
    let mut path_length = 0.0;
    let stage = format!("{STAGE} from {} + {}", inputs.lidar, inputs.imu);
    let progress = std::cell::Cell::new((0u64, 1u64));
    let started = std::time::Instant::now();
    let mut last_report = std::time::Instant::now();
    let mut failure: Option<anyhow::Error> = None;
    let lidar_index: BTreeMap<String, u8> = lidar_frames.iter().enumerate().map(|(i, f)| (f.clone(), i as u8)).collect();
    // every pose the filter published and every scan it deskewed, as they come
    let mut take = |slam: &mut DimSlamCore, poses: &mut Vec<(f64, Iso)>, path_length: &mut f64| -> Result<()> {
        for published in slam.take_published() {
            let ts = published.timestamp_ns as f64 / 1e9;
            let pose = from_slam(&published.pose);
            if let Some((_, last)) = poses.last() {
                *path_length += (pose.translation.vector - last.translation.vector).norm();
            }
            poses.push((ts, pose));
        }
        if let Some(w) = spool.as_mut() {
            for scan in slam.take_deskewed() {
                let lidar = lidar_index.get(&scan.lidar_frame_id).copied().unwrap_or(0);
                let points: Vec<[f32; 4]> = scan.cloud.points.iter().zip(scan.intensities.iter().chain(std::iter::repeat(&0.0))).map(|(p, i)| [p[0] as f32, p[1] as f32, p[2] as f32, *i]).collect();
                spool_scan(w, scan.cloud.timestamp_ns as f64 / 1e9, lidar, &points)?;
            }
        }
        Ok(())
    };
    let on_progress = |done: u64, total: u64| progress.set((done, total));
    recording.for_each_payload_of(&[&inputs.lidar, &inputs.imu], Some(&on_progress), |which, log, encoding, payload| {
        if cancel.load(Ordering::Relaxed) {
            failure = Some(anyhow::anyhow!(Cancelled));
            return Ok(false);
        }
        if which == 1 {
            let Ok(imu) = dimos_recording::decode_imu(encoding, payload) else { return Ok(true) };
            if imu.header.frame_id.trim_start_matches('/') != imu_frame {
                return Ok(true);
            }
            let [gx, gy, gz] = imu.angular_velocity;
            let [ax, ay, az] = imu.linear_acceleration.map(|a| a * to_ms2);
            let sample = ImuSample { timestamp_ns: stamp_ns(&imu.header), frame_id: slam_imu.clone(), angular_velocity: slam_na::Vector3::new(gx, gy, gz), linear_acceleration: slam_na::Vector3::new(ax, ay, az) };
            slam.handle_imu(&sample, &mount);
        } else {
            let Ok(cloud) = dimos_recording::decode_point_cloud2(encoding, payload) else { return Ok(true) };
            let frame = cloud.header.frame_id.trim_start_matches('/');
            let frame = if frame.is_empty() { "lidar" } else { frame };
            if !lidar_index.contains_key(frame) {
                failure = Some(anyhow::anyhow!("{} has scans in {frame}, which its first scans didn't show: dimSLAM was set up for {}", inputs.lidar, lidar_frames.join(", ")));
                return Ok(false);
            }
            let Ok(scan) = lidar_scan(&cloud, frame) else { return Ok(true) };
            offsets.push((log, cloud.header.ts()));
            slam.handle_cloud(&scan, &mount);
            scans += 1;
        }
        if let Err(error) = take(&mut slam, &mut poses, &mut path_length) {
            failure = Some(error);
            return Ok(false);
        }
        if last_report.elapsed().as_millis() > 250 {
            last_report = std::time::Instant::now();
            let (done, total) = progress.get();
            report(Progress { overall: None, stage: stage.clone(), stage_index: 0, stage_count: 2, done, total, note: format!("{scans} scans, {} poses, {path_length:.1} m of path, {:.0} s", poses.len(), started.elapsed().as_secs_f64()) });
        }
        Ok(true)
    })?;
    if let Some(error) = failure {
        return Err(error);
    }
    drop(take);
    if let Some(mut w) = spool {
        w.flush()?;
    }
    if poses.is_empty() {
        bail!("dimSLAM made no poses from {} + {} ({scans} scans): is {} the lidar the IMU {} is in?", inputs.lidar, inputs.imu, inputs.lidar, inputs.imu);
    }
    let max_speed = max_speed(&poses, lidar_frames.len());
    Ok(Estimate {
        inputs: inputs.clone(),
        lidar_frames,
        imu_frame,
        body_frame,
        imu_mount,
        imu_mount_from_tf,
        acc_in_ms2,
        point_times,
        clock_offset: crate::clock::offset(offsets),
        poses,
        scans,
        path_length,
        max_speed,
    })
}

/// One deskewed scan onto the spool `write` reads: its time, its lidar's index, its point count, then x, y, z,
/// intensity (f32) each.
fn spool_scan(w: &mut impl Write, ts: f64, lidar: u8, points: &[[f32; 4]]) -> std::io::Result<()> {
    w.write_all(&ts.to_le_bytes())?;
    w.write_all(&[lidar])?;
    w.write_all(&(points.len() as u32).to_le_bytes())?;
    for p in points {
        for v in p {
            w.write_all(&v.to_le_bytes())?;
        }
    }
    Ok(())
}

/// The next scan on the spool: its time, lidar index and points (x, y, z, intensity), None at its end.
fn read_spooled(reader: &mut impl Read) -> Result<Option<(f64, u8, Vec<[f32; 4]>)>> {
    let mut head = [0u8; 13];
    match reader.read_exact(&mut head) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error.into()),
    }
    let ts = f64::from_le_bytes(head[0..8].try_into().unwrap());
    let n = u32::from_le_bytes(head[9..13].try_into().unwrap()) as usize;
    let mut raw = vec![0u8; n * 16];
    reader.read_exact(&mut raw)?;
    let points = raw.chunks_exact(16).map(|p| std::array::from_fn(|i| f32::from_le_bytes(p[i * 4..i * 4 + 4].try_into().unwrap()))).collect();
    Ok(Some((ts, head[8], points)))
}

/// What `write` put into the recording.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Written {
    /// the odometry's frames: parent (odom) → child (the body, the root above the lidars)
    pub parent: String,
    pub child: String,
    /// the odometry went on the tf too (else the recording's own odometry already moves the lidars there)
    pub on_tf: bool,
    pub poses: usize,
    pub clouds: usize,
}

/// The frame dimSLAM's odometry hangs from: odom, or dimslam_odom when tf has an odom already.
fn odometry_parent(tree: &TfTree) -> String {
    if tree.frames().iter().any(|f| f == ODOM_FRAME) { "dimslam_odom".to_string() } else { ODOM_FRAME.to_string() }
}

/// Writes `estimate` into the recording at `path` in place: the odometry, the tf edge above the body (only when
/// nothing moves the lidars yet: a recording with its own odometry keeps its tf), and (an .mcap, given the spool
/// `estimate` filled) dimSLAM's deskewed scans, each in its lidar's frame.
pub fn write(path: &Path, tree: &TfTree, estimate: &Estimate, spool: Option<&Path>, generation: f64) -> Result<Written> {
    let parent = odometry_parent(tree);
    let child = estimate.body_frame.clone();
    let offset = estimate.clock_offset;
    let samples: Vec<dimos_recording::tf_edit::Sample> = estimate.poses.iter().map(|(t, pose)| {
        let (translation, rotation) = parts(pose);
        (t + offset, translation, rotation)
    }).collect();
    let on_tf = !moved_by_tf(tree, &estimate.lidar_frames[0]);
    if on_tf {
        dimos_recording::tf_edit::replace_edge(path, &parent, &child, &samples, generation)?;
    }
    let odometry: Vec<(f64, Vec<u8>)> = samples
        .iter()
        .map(|(t, position, orientation)| (*t, lcm::encode_odometry(&Odometry { header: Header::at(*t, &parent), child_frame_id: child.clone(), pose: Pose { position: *position, orientation: *orientation } })))
        .collect();
    let mut clouds = 0;
    match dimos_recording::format_of(path)? {
        Format::Db => {
            let mut connection = dimos_recording::db::Connection::open(path)?;
            dimos_recording::db::write_stream(&mut connection, ODOMETRY_TOPIC.trim_start_matches('/'), lcm::ODOMETRY_TYPE, &odometry)?;
        }
        Format::Mcap => {
            // both replaced: scans deskewed along the old poses don't go with new ones
            let mut appender = dimos_recording::mcap_io::replacing(path, &[ODOMETRY_TOPIC, CLOUD_TOPIC], &[])?;
            let metadata = |kind: &str| BTreeMap::from([(LCM_TYPE_KEY.to_string(), kind.to_string()), (GENERATION_KEY.to_string(), format!("{generation:.6}"))]);
            let odometry_channel = appender.channel(ODOMETRY_TOPIC, 0, "lcm", &metadata(lcm::ODOMETRY_TYPE));
            let mut cloud_metadata = metadata(lcm::POINT_CLOUD2_TYPE);
            cloud_metadata.insert(DERIVED_FROM_KEY.to_string(), estimate.inputs.lidar.clone());
            let cloud_channel = spool.map(|_| appender.channel(CLOUD_TOPIC, 0, "lcm", &cloud_metadata));
            let mut reader = spool.map(|path| std::fs::File::open(path).map(BufReader::new)).transpose()?;
            // the odometry and the scans in time order (dimSLAM deskews a scan once the filter has passed it)
            let mut next_scan = match reader.as_mut() {
                Some(reader) => read_spooled(reader)?,
                None => None,
            };
            let mut odometry = odometry.into_iter().peekable();
            loop {
                let scan_first = match (&next_scan, odometry.peek()) {
                    (None, None) => break,
                    (Some(_), None) => true,
                    (None, Some(_)) => false,
                    (Some((ts, _, _)), Some((t, _))) => ts + offset <= *t,
                };
                if scan_first {
                    let (ts, lidar, raw) = next_scan.take().expect("checked above");
                    let t = ts + offset;
                    let frame = estimate.lidar_frames.get(lidar as usize).unwrap_or(&estimate.lidar_frames[0]);
                    let points: Vec<[f32; 3]> = raw.iter().map(|p| [p[0], p[1], p[2]]).collect();
                    let intensity: Vec<f32> = raw.iter().map(|p| p[3]).collect();
                    let cloud = lcm::encode_xyz_cloud(&Header::at(t, frame), &points, Some(&intensity));
                    appender.write_stream(cloud_channel.expect("a spool has its channel"), (t.max(0.0) * 1e9) as u64, cloud)?;
                    clouds += 1;
                    next_scan = read_spooled(reader.as_mut().expect("a scan came from it"))?;
                } else {
                    let (t, payload) = odometry.next().expect("checked above");
                    appender.write_stream(odometry_channel, (t.max(0.0) * 1e9) as u64, payload)?;
                }
            }
            appender.finish()?;
        }
    }
    Ok(Written { parent, child, on_tf, poses: samples.len(), clouds })
}

#[cfg(test)]
mod tests {
    use super::*;
    use dimos_recording::lcm::PointField;

    fn stream(name: &str, type_name: &str, count: u64) -> StreamInfo {
        StreamInfo { name: name.into(), type_name: type_name.into(), kind: Kind::of(type_name), count, derived_from: None }
    }

    #[test]
    fn a_lidar_and_an_imu_with_no_odometry_get_dimslam() {
        let any = |s: &StreamInfo| s.count > 0;
        let office = vec![stream("/livox/lidar", "sensor_msgs/msg/PointCloud2", 4717), stream("/livox/imu", "sensor_msgs/msg/Imu", 94634), stream("/tf", "tf2_msgs/msg/TFMessage", 2000)];
        assert_eq!(inputs(&office, any), Some(Inputs { lidar: "/livox/lidar".into(), imu: "/livox/imu".into() }));
        // the only IMU, under another prefix
        let apart = vec![stream("/lidar", "sensor_msgs.PointCloud2", 10), stream("/go2/imu", "sensor_msgs.Imu", 10), stream("/global_map", "sensor_msgs.PointCloud2", 99)];
        assert_eq!(inputs(&apart, any), Some(Inputs { lidar: "/lidar".into(), imu: "/go2/imu".into() }));
        // two IMUs, neither beside the lidar: which one is in it isn't known
        let mut two = apart.clone();
        two.push(stream("/camera/imu", "sensor_msgs.Imu", 10));
        assert_eq!(inputs(&two, any), None);
        // the prefix decides between two
        two.push(stream("/imu", "sensor_msgs.Imu", 10));
        assert_eq!(inputs(&two, any).unwrap().imu, "/imu");
        // odometry already places the scans
        let mut placed = office.clone();
        placed.push(stream("/odom", "nav_msgs/msg/Odometry", 100));
        assert_eq!(inputs(&placed, any), None);
        // a corrected copy isn't a lidar to run it on
        let mut copy = vec![stream("/imu", "sensor_msgs.Imu", 10), stream("/dimslam_lidar", "sensor_msgs.PointCloud2", 10)];
        copy[1].derived_from = Some("/lidar".into());
        assert_eq!(inputs(&copy, any), None);
    }

    #[test]
    fn tf_that_moves_the_lidar_needs_no_dimslam() {
        let mut tree = TfTree::default();
        for t in 0..3 {
            tree.add(t as f64, "base_link", "livox_frame", iso([0.1, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]));
        }
        tree.finish();
        assert!(!moved_by_tf(&tree, "livox_frame"));
        // the body: the top of the static tree, the lidar itself with no tf
        assert_eq!(static_root(&tree, "livox_frame"), "base_link");
        assert_eq!(static_root(&TfTree::default(), "lidar"), "lidar");
        for t in 0..3 {
            tree.add(t as f64, "odom", "base_link", iso([t as f64, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]));
        }
        tree.finish();
        assert!(moved_by_tf(&tree, "livox_frame"));
        assert_eq!(static_root(&tree, "livox_frame"), "base_link", "not the world the odometry moves it in");
    }

    /// what write leaves in an .mcap: the edge above the lidar's static tree, the odometry, the deskewed scans (named
    /// a copy of the raw lidar, each in its lidar's frame), and the map build places the copy through the new edge; a
    /// recording whose own odometry moves the lidar keeps its tf
    #[test]
    fn the_estimate_goes_into_the_recording_and_places_the_scans() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("rig.mcap");
        let tf_static = lcm::encode_tf(&[lcm::TfEdge { header: Header::at(1.0, "base_link"), child: "livox_frame".into(), translation: [0.0, 0.0, 0.5], rotation: [0.0, 0.0, 0.0, 1.0] }]);
        let raw: Vec<(&str, &str, &str, f64, Vec<u8>)> = (0..5)
            .map(|i| ("/livox/lidar", "lcm", lcm::POINT_CLOUD2_TYPE, 1.0 + i as f64 * 0.1, lcm::encode_xyz_cloud(&Header::at(1.0 + i as f64 * 0.1, "livox_frame"), &[[2.0, 0.0, 0.0]], None)))
            .chain([("/tf_static", "lcm", lcm::TF_TYPE, 1.0, tf_static), ("/livox/imu", "lcm", lcm::IMU_TYPE, 1.0, vec![0; 8])])
            .collect();
        dimos_recording::mcap_io::write_fixture(&path, &raw);
        let recording = Recording::open(&path).unwrap();
        let tree = crate::frames::tf_tree(&recording).unwrap();
        drop(recording);
        // base_link walking along x at 1 m/s
        let poses: Vec<(f64, Iso)> = (0..5).map(|i| (1.1 + i as f64 * 0.1, iso([0.1 * i as f64, 0.0, 0.0], [0.0, 0.0, 0.0, 1.0]))).collect();
        let spool = dir.path().join("spool");
        let mut w = BufWriter::new(std::fs::File::create(&spool).unwrap());
        for (t, _) in &poses {
            spool_scan(&mut w, *t, 0, &[[2.0, 0.0, 0.0, 7.0]]).unwrap();
        }
        drop(w);
        let estimate = Estimate {
            inputs: Inputs { lidar: "/livox/lidar".into(), imu: "/livox/imu".into() },
            lidar_frames: vec!["livox_frame".into()],
            imu_frame: "livox_frame".into(),
            body_frame: "base_link".into(),
            imu_mount: Iso::identity(),
            imu_mount_from_tf: false,
            acc_in_ms2: true,
            point_times: true,
            clock_offset: 0.0,
            poses,
            scans: 5,
            path_length: 0.4,
            max_speed: 1.0,
        };
        let written = write(&path, &tree, &estimate, Some(&spool), 1.0).unwrap();
        assert_eq!((written.parent.as_str(), written.child.as_str(), written.on_tf, written.poses, written.clouds), ("odom", "base_link", true, 5, 5));

        let recording = Recording::open(&path).unwrap();
        let streams = recording.streams().unwrap();
        let copy = streams.iter().find(|s| s.name == CLOUD_TOPIC).unwrap();
        assert_eq!((copy.count, copy.derived_from.as_deref()), (5, Some("/livox/lidar")));
        assert_eq!(streams.iter().find(|s| s.name == ODOMETRY_TOPIC).unwrap().kind, Kind::Odometry);
        assert_eq!(inputs(&streams, |s| s.count > 0), None, "it has odometry now");
        assert!(deskew_inputs(&streams, |s| s.count > 0).is_some(), "it can still be deskewed");
        let tree = crate::frames::tf_tree(&recording).unwrap();
        assert!(moved_by_tf(&tree, "livox_frame"));
        let base = tree.lookup("odom", "base_link", 1.3, 0.01).unwrap();
        let (t, _) = parts(&base);
        assert!((t[0] - 0.2).abs() < 1e-6 && t[1].abs() < 1e-6 && t[2].abs() < 1e-6, "{t:?}");
        let analysis = crate::frames::analyze(&recording, &tree).unwrap();
        assert_eq!(analysis.default_cloud.as_deref(), Some(CLOUD_TOPIC), "the deskewed copy before the raw scans");
        drop(recording);
        // a second run: tf already moves the lidar, so only the streams are replaced
        let again = write(&path, &tree, &estimate, Some(&spool), 2.0).unwrap();
        assert_eq!((again.parent.as_str(), again.on_tf), ("dimslam_odom", false));
    }

    fn cloud(fields: &[(&str, u32, u8)], step: u32, points: &[Vec<u8>]) -> PointCloud2 {
        PointCloud2 {
            header: Header::at(100.0, "livox_frame"),
            height: 1,
            width: points.len() as u32,
            fields: fields.iter().map(|(name, offset, datatype)| PointField { name: name.to_string(), offset: *offset, datatype: *datatype, count: 1 }).collect(),
            is_bigendian: false,
            point_step: step,
            row_step: step * points.len() as u32,
            data: points.concat(),
            is_dense: true,
        }
    }

    #[test]
    fn point_times_come_from_whichever_field_has_them() {
        let xyz = |x: f32| [x.to_le_bytes(), 2f32.to_le_bytes(), 3f32.to_le_bytes()].concat();
        // Livox's ROS driver: offset_time (ns) and an absolute timestamp (s)
        let livox = cloud(&[("x", 0, 7), ("y", 4, 7), ("z", 8, 7), ("intensity", 12, 7), ("tag", 16, 2), ("line", 17, 2), ("offset_time", 20, 6), ("timestamp", 24, 8)], 32, &[[xyz(1.0), 17f32.to_le_bytes().to_vec(), vec![0x10, 3, 0, 0], 5_000_000u32.to_le_bytes().to_vec(), 100.005f64.to_le_bytes().to_vec()].concat()]);
        let scan = lidar_scan(&livox, "lidar").unwrap();
        assert_eq!((scan.points[0], scan.intensities[0], scan.tags[0], scan.offsets_ns[0], scan.timestamp_ns), ([1.0, 2.0, 3.0], 17.0, 0x10, 5_000_000, 100_000_000_000));
        // only the absolute timestamp, in ns
        let absolute = cloud(&[("x", 0, 7), ("y", 4, 7), ("z", 8, 7), ("timestamp", 16, 8)], 24, &[[xyz(1.0), vec![0; 4], (100.002e9f64).to_le_bytes().to_vec()].concat()]);
        assert!((lidar_scan(&absolute, "lidar").unwrap().offsets_ns[0] as i64 - 2_000_000).abs() < 1000);
        // a relative time in seconds; none at all
        let relative = cloud(&[("x", 0, 7), ("y", 4, 7), ("z", 8, 7), ("time", 12, 7)], 16, &[[xyz(1.0), 0.01f32.to_le_bytes().to_vec()].concat()]);
        assert!((lidar_scan(&relative, "lidar").unwrap().offsets_ns[0] as i64 - 10_000_000).abs() < 1000);
        let bare = lidar_scan(&cloud(&[("x", 0, 7), ("y", 4, 7), ("z", 8, 7)], 12, &[xyz(1.0)]), "lidar").unwrap();
        assert!(bare.offsets_ns.is_empty() && bare.tags.is_empty() && bare.intensities.is_empty());
    }
}
