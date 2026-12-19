//! icp_stitch's ICP stage (github.com/jeff-hykin/icp_stitch `pgo.rs`, itself gsc_pgo offline_pgo.py on Open3D), in
//! process: keyframes by motion, body-frame submaps around revisited keyframes (Open3D `voxel_down_sample` + hybrid
//! normals), point-to-plane ICP with Open3D's `registration_icp` semantics, the candidate pairs thinned to one per
//! stretch of path, and each accepted registration a Huber-robust between factor. Its knobs are `StitchOptions`, whose
//! defaults are icp_stitch's `Tuning`.
use crate::correct::StitchOptions;
use crate::tf::Iso;
use kiddo::{ImmutableKdTree, SquaredEuclidean};
use nalgebra::{Matrix3, Rotation3, SymmetricEigen, Translation3, UnitQuaternion, Vector3};
use rayon::prelude::*;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::num::NonZero;

/// icp_stitch `select_keyframes`: indices into `trajectory` where the pose moved past either threshold since the last
/// keyframe (the first sample always is one).
pub fn select_keyframes(trajectory: &[(f64, Iso)], translation_m: f64, rotation_deg: f64) -> Vec<usize> {
    let mut indices = Vec::new();
    let Some(first) = trajectory.first() else { return indices };
    indices.push(0);
    let mut previous = first.1;
    for (index, (_, pose)) in trajectory.iter().enumerate().skip(1) {
        let moved = (pose.translation.vector - previous.translation.vector).norm();
        let turned = (previous.inverse() * pose).rotation.angle().to_degrees();
        if moved > translation_m || turned > rotation_deg {
            indices.push(index);
            previous = *pose;
        }
    }
    indices
}

/// Open3D `voxel_down_sample`: cells indexed from the cloud's min bound, each occupied cell gives its points' centroid.
pub fn o3d_voxel_downsample(points: &[[f64; 3]], voxel: f64) -> Vec<[f64; 3]> {
    if points.is_empty() || voxel <= 0.0 {
        return points.to_vec();
    }
    let mut min_bound = [f64::INFINITY; 3];
    for p in points {
        for i in 0..3 {
            min_bound[i] = min_bound[i].min(p[i]);
        }
    }
    let mut cells: BTreeMap<(i64, i64, i64), ([f64; 3], u32)> = BTreeMap::new();
    for p in points {
        let key = (((p[0] - min_bound[0]) / voxel).floor() as i64, ((p[1] - min_bound[1]) / voxel).floor() as i64, ((p[2] - min_bound[2]) / voxel).floor() as i64);
        let entry = cells.entry(key).or_insert(([0.0; 3], 0));
        for i in 0..3 {
            entry.0[i] += p[i];
        }
        entry.1 += 1;
    }
    cells.values().map(|(sum, count)| [sum[0] / *count as f64, sum[1] / *count as f64, sum[2] / *count as f64]).collect()
}

/// A voxelized cloud with a normal per point and a kd-tree over it: a submap, or one side of a seam.
pub struct Submap {
    pub points: Vec<[f64; 3]>,
    pub normals: Vec<Vector3<f64>>,
    tree: ImmutableKdTree<f64, 3>,
}

impl Submap {
    /// Open3D `estimate_normals(KDTreeSearchParamHybrid(radius, max_nn))`: the smallest eigenvector of up to `max_nn`
    /// neighbours within `radius`, (0, 0, 1) when fewer than 3.
    pub fn new(points: Vec<[f64; 3]>, normal_radius_m: f64, normal_max_nn: usize) -> Submap {
        let tree = ImmutableKdTree::new_from_slice(&points);
        let radius_sq = normal_radius_m * normal_radius_m;
        let normals = points
            .par_iter()
            .map(|query| {
                let near: Vec<usize> = tree.nearest_n::<SquaredEuclidean>(query, NonZero::new(normal_max_nn.max(1)).unwrap()).into_iter().filter(|n| n.distance <= radius_sq).map(|n| n.item as usize).collect();
                if near.len() < 3 {
                    return Vector3::z();
                }
                let mean = near.iter().map(|&i| Vector3::from(points[i])).sum::<Vector3<f64>>() / near.len() as f64;
                let mut covariance = Matrix3::zeros();
                for &i in &near {
                    let d = Vector3::from(points[i]) - mean;
                    covariance += d * d.transpose();
                }
                let eigen = SymmetricEigen::new(covariance);
                let smallest = (0..3).min_by(|a, b| eigen.eigenvalues[*a].total_cmp(&eigen.eigenvalues[*b])).unwrap();
                eigen.eigenvectors.column(smallest).into_owned()
            })
            .collect();
        Submap { points, normals, tree }
    }

    pub fn len(&self) -> usize {
        self.points.len()
    }

    pub fn is_empty(&self) -> bool {
        self.points.is_empty()
    }
}

/// Open3D `RegistrationResult`: fitness = correspondences / source points, inlier RMSE = RMS correspondence distance.
#[derive(Debug, Clone, Copy)]
pub struct Registration {
    pub fitness: f64,
    pub inlier_rmse: f64,
    /// target ← source
    pub transform: Iso,
}

fn correspondences(source: &[[f64; 3]], target: &Submap, transform: &Iso, max_corr: f64) -> (Vec<(usize, usize)>, f64, f64) {
    let max_sq = max_corr * max_corr;
    let found: Vec<(usize, usize, f64)> = source
        .par_iter()
        .enumerate()
        .filter_map(|(index, p)| {
            let moved = transform * nalgebra::Point3::from(Vector3::from(*p));
            let nearest = target.tree.nearest_one::<SquaredEuclidean>(&[moved.x, moved.y, moved.z]);
            (nearest.distance <= max_sq).then_some((index, nearest.item as usize, nearest.distance))
        })
        .collect();
    let fitness = if source.is_empty() { 0.0 } else { found.len() as f64 / source.len() as f64 };
    let rmse = if found.is_empty() { 0.0 } else { (found.iter().map(|f| f.2).sum::<f64>() / found.len() as f64).sqrt() };
    (found.into_iter().map(|(a, b, _)| (a, b)).collect(), fitness, rmse)
}

/// Open3D `registration_icp` with `TransformationEstimationPointToPlane` and `ICPConvergenceCriteria(max_iterations)`
/// (relative fitness and RMSE 1e-6): per iteration a Gauss-Newton step on the point-to-plane residuals of the current
/// correspondences, applied as Open3D's Euler update Rz·Ry·Rx.
pub fn icp_point_to_plane(source: &[[f64; 3]], target: &Submap, initial: &Iso, max_corr: f64, max_iterations: usize) -> Registration {
    let mut transform = *initial;
    let (mut pairs, mut fitness, mut rmse) = correspondences(source, target, &transform, max_corr);
    for _ in 0..max_iterations {
        if pairs.len() < 6 {
            break;
        }
        let (jtj, jtr) = pairs
            .par_iter()
            .fold(
                || (nalgebra::Matrix6::<f64>::zeros(), nalgebra::Vector6::<f64>::zeros()),
                |(mut jtj, mut jtr), &(s, t)| {
                    let moved = (transform * nalgebra::Point3::from(Vector3::from(source[s]))).coords;
                    let normal = target.normals[t];
                    let residual = (moved - Vector3::from(target.points[t])).dot(&normal);
                    let rotational = moved.cross(&normal);
                    let jacobian = nalgebra::Vector6::new(rotational.x, rotational.y, rotational.z, normal.x, normal.y, normal.z);
                    jtj += jacobian * jacobian.transpose();
                    jtr += jacobian * residual;
                    (jtj, jtr)
                },
            )
            .reduce(|| (nalgebra::Matrix6::zeros(), nalgebra::Vector6::zeros()), |a, b| (a.0 + b.0, a.1 + b.1));
        let Some(xi) = jtj.lu().solve(&(-jtr)) else { break };
        let rotation = Rotation3::from_axis_angle(&Vector3::z_axis(), xi[2]) * Rotation3::from_axis_angle(&Vector3::y_axis(), xi[1]) * Rotation3::from_axis_angle(&Vector3::x_axis(), xi[0]);
        let update = Iso::from_parts(Translation3::new(xi[3], xi[4], xi[5]), UnitQuaternion::from_rotation_matrix(&rotation));
        transform = update * transform;
        let (next_pairs, next_fitness, next_rmse) = correspondences(source, target, &transform, max_corr);
        let converged = (next_fitness - fitness).abs() < 1e-6 && (next_rmse - rmse).abs() < 1e-6;
        (pairs, fitness, rmse) = (next_pairs, next_fitness, next_rmse);
        if converged {
            break;
        }
    }
    Registration { fitness, inlier_rmse: rmse, transform }
}

/// Open3D's default ICP iteration cap (`ICPConvergenceCriteria.max_iteration`).
pub const ICP_MAX_ITERATIONS: usize = 30;
/// icp_stitch's submap normals: KDTreeSearchParamHybrid(radius 0.5 m, 30 neighbours).
pub const SUBMAP_NORMAL_RADIUS_M: f64 = 0.5;
pub const SUBMAP_NORMAL_MAX_NN: usize = 30;

/// icp_stitch `thin_pairs_by_path_section`: at most one pair per `section_length` m of path (by arc length over
/// `positions`), greedy in the given order; `section_length <= 0` keeps all.
pub fn thin_pairs_by_path_section(pairs: &[(usize, usize)], positions: &[Vector3<f64>], section_length: f64) -> Vec<(usize, usize)> {
    if section_length <= 0.0 {
        return pairs.to_vec();
    }
    let mut arc = vec![0.0; positions.len()];
    for i in 1..positions.len() {
        arc[i] = arc[i - 1] + (positions[i] - positions[i - 1]).norm();
    }
    let section = |i: usize| (arc[i] / section_length).floor() as i64;
    let mut used = HashSet::new();
    let mut kept = Vec::new();
    for &(a, b) in pairs {
        if used.contains(&section(a)) || used.contains(&section(b)) {
            continue;
        }
        used.insert(section(a));
        used.insert(section(b));
        kept.push((a, b));
    }
    kept
}

/// icp_stitch's revisit candidates: keyframe pairs within `icp_radius_m` of each other at `positions` (the start
/// solution) and at least `icp_min_dt_s` apart in time, nearest first, thinned by `closure_spacing`.
pub fn candidate_pairs(positions: &[Vector3<f64>], times: &[f64], options: &StitchOptions) -> (usize, Vec<(usize, usize)>) {
    let radius_sq = options.icp_radius_m * options.icp_radius_m;
    let tree = ImmutableKdTree::<f64, 3>::new_from_slice(&positions.iter().map(|p| [p.x, p.y, p.z]).collect::<Vec<_>>());
    let mut pairs: Vec<(usize, usize, f64)> = Vec::new();
    for (first, position) in positions.iter().enumerate() {
        for near in tree.within_unsorted::<SquaredEuclidean>(&[position.x, position.y, position.z], radius_sq) {
            let second = near.item as usize;
            if second > first && (times[second] - times[first]).abs() >= options.icp_min_dt_s {
                pairs.push((first, second, near.distance.sqrt()));
            }
        }
    }
    pairs.sort_by(|a, b| a.2.total_cmp(&b.2).then(a.0.cmp(&b.0)).then(a.1.cmp(&b.1)));
    let all: Vec<(usize, usize)> = pairs.iter().map(|p| (p.0, p.1)).collect();
    (all.len(), thin_pairs_by_path_section(&all, positions, options.closure_spacing))
}

/// Gathers each involved keyframe's submap points (in its own body frame, through the raw odometry): every scan within
/// `submap_half_s` of the keyframe, as the parameter is documented (icp_stitch's Tuning: "accumulate scans within +/-
/// this of a keyframe time into its submap"). icp_stitch's own build_submaps hands a scan only to its nearest keyframe,
/// which with keyframes every 0.5 m leaves a walking rig's submap one or two scans and the parameter inert.
pub struct SubmapBuilder<'a> {
    times: &'a [f64],
    raw: &'a [Iso],
    involved: Vec<usize>,
    half_s: f64,
    pub chunks: HashMap<usize, Vec<[f64; 3]>>,
}

impl<'a> SubmapBuilder<'a> {
    pub fn new(times: &'a [f64], raw: &'a [Iso], involved: &HashSet<usize>, half_s: f64) -> Self {
        let mut involved: Vec<usize> = involved.iter().copied().collect();
        involved.sort_by(|a, b| times[*a].total_cmp(&times[*b]));
        SubmapBuilder { times, raw, involved, half_s, chunks: HashMap::new() }
    }

    /// One scan: its time, raw pose (parent ← sensor) and points in the sensor frame.
    pub fn add(&mut self, ts: f64, pose: &Iso, points: &[[f32; 3]]) {
        let from = self.involved.partition_point(|k| self.times[*k] < ts - self.half_s);
        for &keyframe in &self.involved[from..] {
            if self.times[keyframe] > ts + self.half_s {
                break;
            }
            let into_body = self.raw[keyframe].inverse() * pose;
            let chunk = self.chunks.entry(keyframe).or_default();
            chunk.extend(points.iter().map(|p| {
                let q = into_body * nalgebra::Point3::new(p[0] as f64, p[1] as f64, p[2] as f64);
                [q.x, q.y, q.z]
            }));
        }
    }

    pub fn finish(self, voxel: f64) -> HashMap<usize, Submap> {
        self.chunks
            .into_par_iter()
            .filter(|(_, points)| !points.is_empty())
            .map(|(keyframe, points)| (keyframe, Submap::new(o3d_voxel_downsample(&points, voxel), SUBMAP_NORMAL_RADIUS_M, SUBMAP_NORMAL_MAX_NN)))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walls() -> Vec<[f64; 3]> {
        let mut points = Vec::new();
        for i in 0..40 {
            for j in 0..10 {
                points.push([i as f64 * 0.05, 0.0, j as f64 * 0.05]);
                points.push([0.0, i as f64 * 0.05, j as f64 * 0.05]);
                points.push([i as f64 * 0.05, j as f64 * 0.05, 0.0]);
            }
        }
        points
    }

    #[test]
    fn keyframes_by_translation() {
        let trajectory: Vec<(f64, Iso)> = [0.0, 0.2, 0.6, 0.7, 1.3].iter().enumerate().map(|(i, x)| (i as f64, Iso::translation(*x, 0.0, 0.0))).collect();
        assert_eq!(select_keyframes(&trajectory, 0.5, 10.0), vec![0, 2, 4]);
    }

    #[test]
    fn icp_recovers_a_small_offset() {
        let target = Submap::new(walls(), 0.5, 30);
        let truth = Iso::from_parts(Translation3::new(0.05, -0.03, 0.02), UnitQuaternion::from_euler_angles(0.0, 0.0, 0.03));
        let source: Vec<[f64; 3]> = walls().iter().map(|p| {
            let q = truth.inverse() * nalgebra::Point3::from(Vector3::from(*p));
            [q.x, q.y, q.z]
        }).collect();
        let result = icp_point_to_plane(&source, &target, &Iso::identity(), 0.6, ICP_MAX_ITERATIONS);
        assert!(result.fitness > 0.9 && result.inlier_rmse < 0.01, "{result:?}");
        assert!((result.transform.translation.vector - truth.translation.vector).norm() < 5e-3, "{result:?}");
    }

    /// every scan within the half window joins each involved keyframe's submap, not only its nearest keyframe's
    #[test]
    fn a_submap_takes_every_scan_within_its_window() {
        let times = [0.0, 0.4, 0.8, 5.0];
        let raw = [Iso::identity(), Iso::translation(0.5, 0.0, 0.0), Iso::translation(1.0, 0.0, 0.0), Iso::translation(6.0, 0.0, 0.0)];
        let involved: HashSet<usize> = [1, 3].into_iter().collect();
        let mut builder = SubmapBuilder::new(&times, &raw, &involved, 0.95);
        for step in 0..60 {
            let ts = step as f64 * 0.1;
            builder.add(ts, &Iso::translation(ts * 1.25, 0.0, 0.0), &[[0.0, 0.0, 0.0]]);
        }
        // keyframe 1 (0.4 s): scans 0.0 ..= 1.3 s; keyframe 3 (5.0 s): 4.1 ..= 5.9 s
        assert_eq!(builder.chunks[&1].len(), 14);
        assert_eq!(builder.chunks[&3].len(), 19);
        assert!(!builder.chunks.contains_key(&0));
    }

    #[test]
    fn thinning_keeps_one_pair_per_section() {
        let positions: Vec<Vector3<f64>> = (0..10).map(|i| Vector3::new(i as f64, 0.0, 0.0)).collect();
        let pairs = vec![(0, 9), (2, 5), (1, 8)];
        assert_eq!(thin_pairs_by_path_section(&pairs, &positions, 2.0), vec![(0, 9), (2, 5)]);
        assert_eq!(thin_pairs_by_path_section(&pairs, &positions, 0.0), pairs);
    }
}
