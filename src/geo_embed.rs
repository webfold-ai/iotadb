//! `geo_embed` — GeoJSON features as Matryoshka-ordered embeddings, retrieved coarse-to-fine.
//!
//! Three steps, none of them gradient-trained:
//!
//! 1. **Parse.** GeoJSON `Feature` / `FeatureCollection` / bare geometry → [`GeoDoc`]: centroid,
//!    bbox, vertex count, planar area and perimeter (equirectangular, Earth radius 6 371 008.8 m),
//!    and the properties flattened to text.
//! 2. **Featurize.** A fixed raw vector per doc: Fourier location features at octaves `2^0..2^5`,
//!    six shape descriptors, and a signed hashed word-count block over the property text (the same
//!    FNV-1a word hashing `text_embed` uses in modelfold).
//! 3. **Order the basis.** The raw features are z-scored on the fitted corpus and projected onto the
//!    principal components of their correlation matrix, sorted by eigenvalue. Prefix `k` of an
//!    embedding is therefore the best rank-`k` approximation of the corpus geometry, so a truncated
//!    vector keeps the most energy the basis can give it. That is the Matryoshka property
//!    (Kusupati et al., 2022), obtained in closed form instead of by training.
//!
//! Retrieval is two-stage. A coarse prefix scan ranks every stored doc at `coarse_dim`, then the
//! top `k * rerank_factor` candidates are rescored at full dimension.
//!
//! The basis is fixed at fit time. New docs are embedded against it without refitting, so the
//! basis drifts as data drifts; [`GeoIndex::refit`] rebuilds it over everything stored.

use serde_json::Value;

/// Octaves of the location Fourier features: frequencies `2^0 .. 2^(LOC_OCTAVES-1)`.
pub const LOC_OCTAVES: usize = 6;
/// Shape descriptors: `ln(1+area)`, `ln(1+perimeter)`, compactness, `ln(1+vertices)`, `ln(1+w)`, `ln(1+h)`.
pub const SHAPE_DIM: usize = 6;
/// Width of the signed hashed word block over the property text.
pub const HASH_DIM: usize = 128;
/// Raw feature width before the basis is applied.
pub const RAW_DIM: usize = 4 * LOC_OCTAVES + SHAPE_DIM + HASH_DIM;

const EARTH_RADIUS_M: f64 = 6_371_008.8;

#[derive(Debug, PartialEq)]
pub enum GeoError {
    /// The body is not valid JSON.
    Json(String),
    /// The JSON parses but is not a GeoJSON object this module understands.
    Shape(&'static str),
}

impl std::fmt::Display for GeoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            GeoError::Json(e) => write!(f, "invalid JSON: {e}"),
            GeoError::Shape(s) => write!(f, "not GeoJSON: {s}"),
        }
    }
}

/// One parsed GeoJSON feature.
#[derive(Clone, Debug, PartialEq)]
pub struct GeoDoc {
    pub id: u64,
    pub geometry_type: String,
    /// Mean of all vertices. Not the area centroid, which is cheap to add later if it matters.
    pub lon: f64,
    pub lat: f64,
    /// `[min_lon, min_lat, max_lon, max_lat]`.
    pub bbox: [f64; 4],
    pub vertices: usize,
    /// Planar area of polygon rings, outer minus holes. Zero for points and lines.
    pub area_m2: f64,
    /// Summed length of every ring or line segment chain.
    pub perimeter_m: f64,
    /// Properties flattened to `key value` text, nested keys joined with `.`.
    pub text: String,
}

/// Parse a GeoJSON body into docs. Feature ids come from an integer `id` member when present,
/// otherwise from `next_id` upward in document order.
pub fn parse_geojson(body: &str, next_id: u64) -> Result<Vec<GeoDoc>, GeoError> {
    let root: Value = serde_json::from_str(body).map_err(|e| GeoError::Json(e.to_string()))?;
    match root.get("type").and_then(Value::as_str) {
        Some("FeatureCollection") => {
            let features = root
                .get("features")
                .and_then(Value::as_array)
                .ok_or(GeoError::Shape("FeatureCollection without features array"))?;
            assign_ids(features, next_id)
        }
        Some("Feature") => Ok(vec![feature_to_doc(&root, next_id)?]),
        Some(_) => Ok(vec![feature_to_doc(
            &Value::Object(wrap_geometry(&root)),
            next_id,
        )?]),
        None => Err(GeoError::Shape("missing \"type\"")),
    }
}

/// Parse a single query: either a GeoJSON feature / geometry, or `{"lon":..,"lat":..,"text":..}`.
pub fn parse_query(body: &str) -> Result<GeoDoc, GeoError> {
    let root: Value = serde_json::from_str(body).map_err(|e| GeoError::Json(e.to_string()))?;
    if root.get("type").is_some() {
        let mut docs = parse_geojson(body, 0)?;
        return docs
            .drain(..)
            .next()
            .ok_or(GeoError::Shape("empty GeoJSON"));
    }
    let lon = root
        .get("lon")
        .and_then(Value::as_f64)
        .ok_or(GeoError::Shape("query needs lon"))?;
    let lat = root
        .get("lat")
        .and_then(Value::as_f64)
        .ok_or(GeoError::Shape("query needs lat"))?;
    let text = root
        .get("text")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    Ok(GeoDoc {
        id: 0,
        geometry_type: "Point".into(),
        lon,
        lat,
        bbox: [lon, lat, lon, lat],
        vertices: 1,
        area_m2: 0.0,
        perimeter_m: 0.0,
        text,
    })
}

/// Build docs from a list of features. Explicit integer ids are kept. A feature without one gets the
/// next id that no explicit id in the batch uses, so the two can never collide. Duplicate explicit
/// ids within the batch are rejected.
fn assign_ids(features: &[Value], next_id: u64) -> Result<Vec<GeoDoc>, GeoError> {
    let explicit: Vec<Option<u64>> = features
        .iter()
        .map(|f| f.get("id").and_then(Value::as_u64))
        .collect();
    let mut seen = std::collections::HashSet::new();
    for id in explicit.iter().flatten() {
        if !seen.insert(*id) {
            return Err(GeoError::Shape("duplicate feature id in batch"));
        }
    }
    let mut fresh = (next_id..).filter(|id| !seen.contains(id));
    features
        .iter()
        .zip(explicit)
        .map(|(f, id)| {
            let id = match id {
                Some(id) => id,
                None => fresh.next().expect("range is unbounded"),
            };
            feature_to_doc(f, id)
        })
        .collect()
}

fn wrap_geometry(geom: &Value) -> serde_json::Map<String, Value> {
    let mut m = serde_json::Map::new();
    m.insert("type".into(), Value::String("Feature".into()));
    m.insert("geometry".into(), geom.clone());
    m.insert("properties".into(), Value::Null);
    m
}

fn feature_to_doc(feature: &Value, default_id: u64) -> Result<GeoDoc, GeoError> {
    let id = feature
        .get("id")
        .and_then(Value::as_u64)
        .unwrap_or(default_id);
    let geom = feature
        .get("geometry")
        .ok_or(GeoError::Shape("feature without geometry"))?;
    let geometry_type = geom
        .get("type")
        .and_then(Value::as_str)
        .ok_or(GeoError::Shape("geometry without type"))?
        .to_string();
    let coords = geom.get("coordinates");

    let mut positions = Vec::new();
    let mut ring_lengths = 0.0;
    let mut area = 0.0;
    match (geometry_type.as_str(), coords) {
        ("Point", Some(c)) | ("MultiPoint", Some(c)) => collect_positions(c, &mut positions),
        ("LineString", Some(c)) | ("MultiLineString", Some(c)) => {
            for line in lines_of(&geometry_type, c) {
                ring_lengths += chain_length_m(&line);
                collect_into(&line, &mut positions);
            }
        }
        ("Polygon", Some(c)) => {
            let (a, p) = polygon_measures(c, &mut positions);
            area += a;
            ring_lengths += p;
        }
        ("MultiPolygon", Some(c)) => {
            for poly in c
                .as_array()
                .ok_or(GeoError::Shape("MultiPolygon coordinates"))?
            {
                let (a, p) = polygon_measures(poly, &mut positions);
                area += a;
                ring_lengths += p;
            }
        }
        ("GeometryCollection", _) => {
            return Err(GeoError::Shape("GeometryCollection not supported in v1"));
        }
        (_, None) => return Err(GeoError::Shape("geometry without coordinates")),
        _ => return Err(GeoError::Shape("unsupported geometry type")),
    }
    if positions.is_empty() {
        return Err(GeoError::Shape("geometry has no positions"));
    }

    let n = positions.len() as f64;
    let (mut lon, mut lat) = (0.0, 0.0);
    let mut bbox = [f64::MAX, f64::MAX, f64::MIN, f64::MIN];
    for p in &positions {
        lon += p[0];
        lat += p[1];
        bbox[0] = bbox[0].min(p[0]);
        bbox[1] = bbox[1].min(p[1]);
        bbox[2] = bbox[2].max(p[0]);
        bbox[3] = bbox[3].max(p[1]);
    }

    let mut text = String::new();
    if let Some(props) = feature.get("properties").and_then(Value::as_object) {
        flatten_props("", props, &mut text);
    }

    Ok(GeoDoc {
        id,
        geometry_type,
        lon: lon / n,
        lat: lat / n,
        bbox,
        vertices: positions.len(),
        area_m2: area,
        perimeter_m: ring_lengths,
        text,
    })
}

fn lines_of(geometry_type: &str, c: &Value) -> Vec<Vec<[f64; 2]>> {
    let mut out = Vec::new();
    if geometry_type == "LineString" {
        let mut pts = Vec::new();
        collect_positions(c, &mut pts);
        out.push(pts);
    } else if let Some(lines) = c.as_array() {
        for line in lines {
            let mut pts = Vec::new();
            collect_positions(line, &mut pts);
            out.push(pts);
        }
    }
    out
}

/// Area (outer ring minus holes) and total ring length of one polygon. Also pushes its vertices.
fn polygon_measures(rings: &Value, positions: &mut Vec<[f64; 2]>) -> (f64, f64) {
    let Some(rings) = rings.as_array() else {
        return (0.0, 0.0);
    };
    let mut area = 0.0;
    let mut length = 0.0;
    for (i, ring) in rings.iter().enumerate() {
        let mut pts = Vec::new();
        collect_positions(ring, &mut pts);
        let a = ring_area_m2(&pts);
        area += if i == 0 { a } else { -a };
        length += chain_length_m(&pts);
        collect_into(&pts, positions);
    }
    (area.max(0.0), length)
}

fn collect_positions(v: &Value, out: &mut Vec<[f64; 2]>) {
    if let Some(arr) = v.as_array() {
        if arr.len() >= 2 && arr[0].is_number() && arr[1].is_number() {
            out.push([
                arr[0].as_f64().unwrap_or(0.0),
                arr[1].as_f64().unwrap_or(0.0),
            ]);
        } else {
            for item in arr {
                collect_positions(item, out);
            }
        }
    }
}

fn collect_into(src: &[[f64; 2]], dst: &mut Vec<[f64; 2]>) {
    dst.extend_from_slice(src);
}

/// Equirectangular projection about the ring's own mean latitude, so planar shoelace is close to
/// geodesic area at city and regional scale. Not accurate across the antimeridian or near poles.
fn project(pts: &[[f64; 2]]) -> Vec<(f64, f64)> {
    if pts.is_empty() {
        return Vec::new();
    }
    let lat0 = pts.iter().map(|p| p[1]).sum::<f64>() / pts.len() as f64;
    let lon0 = pts[0][0];
    let k = std::f64::consts::PI / 180.0 * EARTH_RADIUS_M;
    let cos0 = (lat0 * std::f64::consts::PI / 180.0).cos();
    pts.iter()
        .map(|p| ((p[0] - lon0) * k * cos0, (p[1] - lat0) * k))
        .collect()
}

fn ring_area_m2(pts: &[[f64; 2]]) -> f64 {
    let xy = project(pts);
    if xy.len() < 3 {
        return 0.0;
    }
    let mut s = 0.0;
    for i in 0..xy.len() {
        let (x1, y1) = xy[i];
        let (x2, y2) = xy[(i + 1) % xy.len()];
        s += x1 * y2 - x2 * y1;
    }
    (s / 2.0).abs()
}

fn chain_length_m(pts: &[[f64; 2]]) -> f64 {
    let xy = project(pts);
    xy.windows(2)
        .map(|w| ((w[1].0 - w[0].0).powi(2) + (w[1].1 - w[0].1).powi(2)).sqrt())
        .sum()
}

fn flatten_props(prefix: &str, props: &serde_json::Map<String, Value>, out: &mut String) {
    for (k, v) in props {
        let key = if prefix.is_empty() {
            k.clone()
        } else {
            format!("{prefix}.{k}")
        };
        match v {
            Value::Null => {}
            Value::Object(inner) => flatten_props(&key, inner, out),
            Value::String(s) => push_piece(out, &key, s),
            Value::Bool(b) => push_piece(out, &key, if *b { "true" } else { "false" }),
            Value::Number(n) => push_piece(out, &key, &n.to_string()),
            Value::Array(items) => {
                for item in items {
                    if let Some(s) = item.as_str() {
                        push_piece(out, &key, s);
                    }
                }
            }
        }
    }
}

fn push_piece(out: &mut String, key: &str, value: &str) {
    if !out.is_empty() {
        out.push(' ');
    }
    out.push_str(key);
    out.push(' ');
    out.push_str(value);
}

// ── fixed featurization ─────────────────────────────────────────────────────────────────────────

fn fnv1a32(bytes: &[u8]) -> u32 {
    let mut h: u32 = 0x811c_9dc5;
    for &b in bytes {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

/// Signed hashed word counts, lowercased, split on non-alphanumerics. Same hashing convention as
/// `modelfold::text_embed`, so a word hashes identically in both places.
fn hash_words(text: &str, out: &mut [f64]) {
    for word in text
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
    {
        let lower = word.to_lowercase();
        let h = fnv1a32(lower.as_bytes());
        let slot = (h as usize) % out.len();
        out[slot] += if (h >> 31) & 1 == 1 { 1.0 } else { -1.0 };
    }
}

/// The raw, pre-basis feature vector of one doc. Length is [`RAW_DIM`].
pub fn raw_features(doc: &GeoDoc) -> Vec<f64> {
    let mut x = Vec::with_capacity(RAW_DIM);
    let lon = doc.lon.to_radians();
    let lat = doc.lat.to_radians();
    for o in 0..LOC_OCTAVES {
        let f = (1u64 << o) as f64;
        x.push((lon * f).sin());
        x.push((lon * f).cos());
        x.push((lat * f).sin());
        x.push((lat * f).cos());
    }
    let w = (doc.bbox[2] - doc.bbox[0]).abs().to_radians()
        * EARTH_RADIUS_M
        * (doc.lat.to_radians()).cos();
    let h = (doc.bbox[3] - doc.bbox[1]).abs().to_radians() * EARTH_RADIUS_M;
    let compact = if doc.perimeter_m > 0.0 {
        (4.0 * std::f64::consts::PI * doc.area_m2 / (doc.perimeter_m * doc.perimeter_m))
            .clamp(0.0, 1.0)
    } else {
        0.0
    };
    x.push((1.0 + doc.area_m2).ln());
    x.push((1.0 + doc.perimeter_m).ln());
    x.push(compact);
    x.push((1.0 + doc.vertices as f64).ln());
    x.push((1.0 + w).ln());
    x.push((1.0 + h).ln());
    let mut hash = vec![0.0; HASH_DIM];
    hash_words(&doc.text, &mut hash);
    let norm = hash.iter().map(|v| v * v).sum::<f64>().sqrt();
    if norm > 0.0 {
        hash.iter_mut().for_each(|v| *v /= norm);
    }
    x.extend_from_slice(&hash);
    debug_assert_eq!(x.len(), RAW_DIM);
    x
}

// ── encoder: z-score + ordered principal basis ──────────────────────────────────────────────────

/// A fitted, fixed embedding basis.
#[derive(Clone, Debug)]
pub struct GeoEncoder {
    mean: Vec<f64>,
    std: Vec<f64>,
    /// `dim` rows of length [`RAW_DIM`], sorted by descending eigenvalue.
    basis: Vec<Vec<f64>>,
    /// `energy[k]` = fraction of corpus variance captured by the first `k+1` components.
    energy: Vec<f64>,
}

impl GeoEncoder {
    /// Fit on a set of docs. `max_dim` caps the basis; the effective dim is `min(max_dim, RAW_DIM)`.
    pub fn fit(docs: &[GeoDoc], max_dim: usize) -> Option<Self> {
        if docs.len() < 2 {
            return None;
        }
        let n = docs.len() as f64;
        let raws: Vec<Vec<f64>> = docs.iter().map(raw_features).collect();
        let mut mean = vec![0.0; RAW_DIM];
        for r in &raws {
            for (m, v) in mean.iter_mut().zip(r) {
                *m += v / n;
            }
        }
        let mut std = vec![0.0; RAW_DIM];
        for r in &raws {
            for ((s, v), m) in std.iter_mut().zip(r).zip(&mean) {
                *s += (v - m).powi(2) / n;
            }
        }
        std.iter_mut().for_each(|s| *s = s.sqrt().max(1e-9));

        // Correlation matrix of the z-scored features.
        let mut cov = vec![vec![0.0; RAW_DIM]; RAW_DIM];
        for r in &raws {
            let z: Vec<f64> = (0..RAW_DIM).map(|j| (r[j] - mean[j]) / std[j]).collect();
            #[allow(clippy::needless_range_loop)]
            // 2-D index arithmetic over cov/z; an iterator would need split_at_mut
            for i in 0..RAW_DIM {
                #[allow(clippy::needless_range_loop)]
                for j in i..RAW_DIM {
                    cov[i][j] += z[i] * z[j] / (n - 1.0);
                }
            }
        }
        #[allow(clippy::needless_range_loop)] // the symmetric fill reads the other triangle of cov
        for i in 0..RAW_DIM {
            #[allow(clippy::needless_range_loop)]
            for j in 0..i {
                cov[i][j] = cov[j][i];
            }
        }

        let (eigvals, eigvecs) = jacobi_eigen(cov);
        let mut order: Vec<usize> = (0..RAW_DIM).collect();
        order.sort_by(|&a, &b| {
            eigvals[b]
                .partial_cmp(&eigvals[a])
                .unwrap_or(std::cmp::Ordering::Equal)
        });

        let dim = max_dim.clamp(1, RAW_DIM);
        let total: f64 = eigvals.iter().map(|v| v.max(0.0)).sum();
        let mut energy = Vec::with_capacity(dim);
        let mut acc = 0.0;
        let mut basis = Vec::with_capacity(dim);
        for &c in order.iter().take(dim) {
            acc += eigvals[c].max(0.0);
            energy.push(if total > 0.0 { acc / total } else { 0.0 });
            // Eigenvector `c` is column `c` of `eigvecs`.
            basis.push((0..RAW_DIM).map(|i| eigvecs[i][c]).collect());
        }
        Some(GeoEncoder {
            mean,
            std,
            basis,
            energy,
        })
    }

    pub fn dim(&self) -> usize {
        self.basis.len()
    }

    /// Cumulative variance fraction per prefix length. Non-decreasing, ending at ≤ 1.
    pub fn energy(&self) -> &[f64] {
        &self.energy
    }

    /// Unit-norm full-dimension embedding of one doc.
    pub fn embed(&self, doc: &GeoDoc) -> Vec<f32> {
        let r = raw_features(doc);
        let z: Vec<f64> = (0..RAW_DIM)
            .map(|j| (r[j] - self.mean[j]) / self.std[j])
            .collect();
        let mut v: Vec<f64> = self
            .basis
            .iter()
            .map(|row| row.iter().zip(&z).map(|(a, b)| a * b).sum())
            .collect();
        let norm = v.iter().map(|x| x * x).sum::<f64>().sqrt();
        if norm > 0.0 {
            v.iter_mut().for_each(|x| *x /= norm);
        }
        v.into_iter().map(|x| x as f32).collect()
    }
}

/// Renormalised prefix: the first `k` coordinates, rescaled to unit length.
pub fn prefix(v: &[f32], k: usize) -> Vec<f32> {
    let k = k.min(v.len());
    let mut out = v[..k].to_vec();
    let norm = out.iter().map(|x| x * x).sum::<f32>().sqrt();
    if norm > 0.0 {
        out.iter_mut().for_each(|x| *x /= norm);
    }
    out
}

/// Cyclic Jacobi eigendecomposition of a symmetric matrix. Returns `(eigenvalues, eigenvectors)`
/// with eigenvectors as columns. Converges to off-diagonal mass below 1e-12 or after 64 sweeps.
pub fn jacobi_eigen(mut a: Vec<Vec<f64>>) -> (Vec<f64>, Vec<Vec<f64>>) {
    let n = a.len();
    let mut v = vec![vec![0.0; n]; n];
    for (i, row) in v.iter_mut().enumerate() {
        row[i] = 1.0;
    }
    for _ in 0..64 {
        let off: f64 = (0..n)
            .flat_map(|i| (0..n).filter(move |&j| j != i).map(move |j| (i, j)))
            .map(|(i, j)| a[i][j] * a[i][j])
            .sum();
        if off < 1e-12 {
            break;
        }
        for p in 0..n {
            for q in (p + 1)..n {
                if a[p][q].abs() < 1e-15 {
                    continue;
                }
                let theta = (a[q][q] - a[p][p]) / (2.0 * a[p][q]);
                let t = theta.signum() / (theta.abs() + (theta * theta + 1.0).sqrt());
                let t = if theta == 0.0 { 1.0 } else { t };
                let c = 1.0 / (t * t + 1.0).sqrt();
                let s = t * c;
                #[allow(clippy::needless_range_loop)]
                // row/column update of the same matrix, indexed both ways
                for k in 0..n {
                    let akp = a[k][p];
                    let akq = a[k][q];
                    a[k][p] = c * akp - s * akq;
                    a[k][q] = s * akp + c * akq;
                }
                #[allow(clippy::needless_range_loop)]
                // row/column update of the same matrix, indexed both ways
                for k in 0..n {
                    let apk = a[p][k];
                    let aqk = a[q][k];
                    a[p][k] = c * apk - s * aqk;
                    a[q][k] = s * apk + c * aqk;
                }
                for row in v.iter_mut() {
                    let vkp = row[p];
                    let vkq = row[q];
                    row[p] = c * vkp - s * vkq;
                    row[q] = s * vkp + c * vkq;
                }
            }
        }
    }
    let eigvals = (0..n).map(|i| a[i][i]).collect();
    (eigvals, v)
}

// ── index: coarse prefix scan + full-dimension rerank ───────────────────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct Hit {
    pub id: u64,
    pub score: f32,
}

/// Stored docs, their full embeddings, and the encoder they were embedded with.
#[derive(Default)]
pub struct GeoIndex {
    encoder: Option<GeoEncoder>,
    docs: Vec<GeoDoc>,
    /// Row-major `docs.len() × dim`, unit rows.
    vecs: Vec<f32>,
    /// Fit size cap for the basis when the first batch arrives.
    max_dim: usize,
}

impl GeoIndex {
    pub fn new(max_dim: usize) -> Self {
        GeoIndex {
            encoder: None,
            docs: Vec::new(),
            vecs: Vec::new(),
            max_dim,
        }
    }

    pub fn len(&self) -> usize {
        self.docs.len()
    }

    pub fn is_empty(&self) -> bool {
        self.docs.is_empty()
    }

    pub fn dim(&self) -> usize {
        self.encoder.as_ref().map_or(0, GeoEncoder::dim)
    }

    pub fn encoder(&self) -> Option<&GeoEncoder> {
        self.encoder.as_ref()
    }

    /// Parse and append a GeoJSON body. Fits the basis on the first batch if none exists yet.
    /// Returns the number of features added.
    pub fn ingest(&mut self, body: &str) -> Result<usize, GeoError> {
        let next_id = self.docs.iter().map(|d| d.id + 1).max().unwrap_or(0);
        let new_docs = parse_geojson(body, next_id)?;
        let taken: std::collections::HashSet<u64> = self.docs.iter().map(|d| d.id).collect();
        if new_docs.iter().any(|d| taken.contains(&d.id)) {
            return Err(GeoError::Shape("feature id already in table"));
        }
        let added = new_docs.len();
        if self.encoder.is_none() {
            let mut fit_set = self.docs.clone();
            fit_set.extend(new_docs.iter().cloned());
            self.encoder = GeoEncoder::fit(&fit_set, self.max_dim);
            if self.encoder.is_none() {
                // Too few docs to fit a basis. Hold them and wait for the next batch.
                self.docs.extend(new_docs);
                return Ok(added);
            }
            self.docs.extend(new_docs);
            self.rebuild_vectors();
            return Ok(added);
        }
        let enc = self.encoder.as_ref().expect("checked above");
        for d in &new_docs {
            self.vecs.extend(enc.embed(d));
        }
        self.docs.extend(new_docs);
        Ok(added)
    }

    /// Refit the basis over every stored doc and re-embed them all.
    pub fn refit(&mut self) {
        self.encoder = GeoEncoder::fit(&self.docs, self.max_dim);
        self.rebuild_vectors();
    }

    fn rebuild_vectors(&mut self) {
        self.vecs.clear();
        if let Some(enc) = &self.encoder {
            for d in &self.docs {
                self.vecs.extend(enc.embed(d));
            }
        }
    }

    /// Embed a query body (GeoJSON or `{"lon","lat","text"}`) against the fixed basis.
    pub fn embed_query(&self, body: &str) -> Result<Vec<f32>, GeoError> {
        let doc = parse_query(body)?;
        let enc = self
            .encoder
            .as_ref()
            .ok_or(GeoError::Shape("index is empty; ingest first"))?;
        Ok(enc.embed(&doc))
    }

    /// Two-stage search. Coarse: rank all docs by cosine on the first `coarse_dim` coordinates.
    /// Rerank: rescore the top `k * rerank_factor` candidates at full dimension and return the best `k`.
    pub fn nearest(
        &self,
        query: &[f32],
        k: usize,
        coarse_dim: usize,
        rerank_factor: usize,
    ) -> Vec<Hit> {
        let dim = self.dim();
        if dim == 0 || query.len() != dim || k == 0 || self.docs.is_empty() {
            return Vec::new();
        }
        let q_coarse = prefix(query, coarse_dim.max(1));
        let mut coarse: Vec<(usize, f32)> = (0..self.docs.len())
            .map(|i| {
                let row = &self.vecs[i * dim..(i + 1) * dim];
                let p = &row[..q_coarse.len()];
                let norm = p.iter().map(|x| x * x).sum::<f32>().sqrt();
                let dot: f32 = p.iter().zip(&q_coarse).map(|(a, b)| a * b).sum();
                (i, if norm > 0.0 { dot / norm } else { 0.0 })
            })
            .collect();
        let take = (k * rerank_factor.max(1)).min(coarse.len());
        coarse.select_nth_unstable_by(take.saturating_sub(1), |a, b| b.1.total_cmp(&a.1));
        coarse.truncate(take);

        let mut scored: Vec<Hit> = coarse
            .into_iter()
            .map(|(i, _)| {
                let row = &self.vecs[i * dim..(i + 1) * dim];
                let dot: f32 = row.iter().zip(query).map(|(a, b)| a * b).sum();
                Hit {
                    id: self.docs[i].id,
                    score: dot,
                }
            })
            .collect();
        scored.sort_by(|a, b| b.score.total_cmp(&a.score));
        scored.truncate(k);
        scored
    }

    /// Stored doc by id, if present.
    pub fn doc(&self, id: u64) -> Option<&GeoDoc> {
        self.docs.iter().find(|d| d.id == id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn point(id: u64, lon: f64, lat: f64, text: &str) -> String {
        format!(
            r#"{{"type":"Feature","id":{id},"geometry":{{"type":"Point","coordinates":[{lon},{lat}]}},"properties":{{"name":"{text}"}}}}"#
        )
    }

    fn collection(features: &[String]) -> String {
        format!(
            r#"{{"type":"FeatureCollection","features":[{}]}}"#,
            features.join(",")
        )
    }

    #[test]
    fn parses_feature_collection_with_ids_and_properties() {
        let body = collection(&[
            point(7, 147.3, -42.9, "hobart"),
            point(9, 151.2, -33.9, "sydney"),
        ]);
        let docs = parse_geojson(&body, 0).unwrap();
        assert_eq!(docs.len(), 2);
        assert_eq!(docs[0].id, 7);
        assert_eq!(docs[1].id, 9);
        assert!(docs[0].text.contains("name hobart"));
        assert!((docs[1].lat + 33.9).abs() < 1e-9);
    }

    #[test]
    fn polygon_area_matches_equatorial_one_degree_square() {
        // A 1° × 1° square at the equator: (R·π/180)² ≈ 1.2308e10 m².
        let body = r#"{"type":"Feature","geometry":{"type":"Polygon","coordinates":[[[0,0],[1,0],[1,1],[0,1],[0,0]]]},"properties":{}}"#;
        let doc = &parse_geojson(body, 0).unwrap()[0];
        let expected = (EARTH_RADIUS_M * std::f64::consts::PI / 180.0).powi(2);
        assert!(
            (doc.area_m2 - expected).abs() / expected < 0.01,
            "area {}",
            doc.area_m2
        );
    }

    #[test]
    fn polygon_holes_are_subtracted() {
        let outer = "[[0,0],[2,0],[2,2],[0,2],[0,0]]";
        let hole = "[[0.5,0.5],[1.5,0.5],[1.5,1.5],[0.5,1.5],[0.5,0.5]]";
        let solid = format!(
            r#"{{"type":"Feature","geometry":{{"type":"Polygon","coordinates":[{outer}]}},"properties":null}}"#
        );
        let holed = format!(
            r#"{{"type":"Feature","geometry":{{"type":"Polygon","coordinates":[{outer},{hole}]}},"properties":null}}"#
        );
        let a = parse_geojson(&solid, 0).unwrap()[0].area_m2;
        let b = parse_geojson(&holed, 0).unwrap()[0].area_m2;
        assert!((a - 4.0 * b / 3.0).abs() / a < 0.01, "solid {a} holed {b}");
    }

    #[test]
    fn mixed_explicit_and_missing_ids_do_not_collide() {
        let no_id = r#"{"type":"Feature","geometry":{"type":"Point","coordinates":[1,1]},"properties":null}"#;
        let body = format!(
            r#"{{"type":"FeatureCollection","features":[{},{}]}}"#,
            point(1, 0.0, 0.0, "a"),
            no_id
        );
        let docs = parse_geojson(&body, 0).unwrap();
        assert_eq!(docs[0].id, 1);
        assert_ne!(docs[1].id, 1, "generated id must not reuse explicit id 1");
    }

    #[test]
    fn duplicate_explicit_ids_in_a_batch_are_rejected() {
        let body = collection(&[point(3, 0.0, 0.0, "a"), point(3, 1.0, 1.0, "b")]);
        assert!(matches!(parse_geojson(&body, 0), Err(GeoError::Shape(_))));
    }

    #[test]
    fn ingest_rejects_ids_already_in_the_table() {
        let mut idx = GeoIndex::new(16);
        let feats: Vec<String> = (0..5)
            .map(|i| point(i, 10.0 + i as f64, 0.0, "x"))
            .collect();
        idx.ingest(&collection(&feats)).unwrap();
        let clash = collection(&[point(2, 50.0, 50.0, "y")]);
        assert!(idx.ingest(&clash).is_err());
        assert_eq!(idx.len(), 5);
    }

    #[test]
    fn rejects_non_geojson() {
        assert!(matches!(
            parse_geojson("not json", 0),
            Err(GeoError::Json(_))
        ));
        assert!(matches!(
            parse_geojson(r#"{"hello":1}"#, 0),
            Err(GeoError::Shape(_))
        ));
    }

    #[test]
    fn energy_is_monotone_and_bounded() {
        let feats: Vec<String> = (0..40)
            .map(|i| {
                point(
                    i,
                    140.0 + i as f64 * 0.3,
                    -45.0 + (i % 7) as f64 * 0.4,
                    if i % 2 == 0 {
                        "park tree"
                    } else {
                        "shop retail"
                    },
                )
            })
            .collect();
        let docs = parse_geojson(&collection(&feats), 0).unwrap();
        let enc = GeoEncoder::fit(&docs, 64).unwrap();
        let e = enc.energy();
        assert_eq!(e.len(), 64);
        assert!(e.windows(2).all(|w| w[1] >= w[0] - 1e-12));
        assert!(*e.last().unwrap() <= 1.0 + 1e-9);
    }

    #[test]
    fn embeddings_are_unit_and_deterministic() {
        let feats: Vec<String> = (0..30)
            .map(|i| point(i, 146.0 + i as f64 * 0.1, -42.0, "x"))
            .collect();
        let docs = parse_geojson(&collection(&feats), 0).unwrap();
        let enc = GeoEncoder::fit(&docs, 32).unwrap();
        let a = enc.embed(&docs[3]);
        let b = enc.embed(&docs[3]);
        assert_eq!(a, b);
        let norm: f32 = a.iter().map(|x| x * x).sum::<f32>().sqrt();
        assert!((norm - 1.0).abs() < 1e-4);
    }

    #[test]
    fn exact_duplicate_is_its_own_nearest_neighbour() {
        let mut idx = GeoIndex::new(64);
        let feats: Vec<String> = (0..200)
            .map(|i| {
                point(
                    i,
                    130.0 + (i as f64 * 0.37).sin() * 10.0,
                    -30.0 + (i as f64 * 0.23).cos() * 5.0,
                    if i % 3 == 0 { "park" } else { "water tank" },
                )
            })
            .collect();
        idx.ingest(&collection(&feats)).unwrap();
        // Query with the exact body of doc 42.
        let q42 = idx.embed_query(&feats[42]).unwrap();
        let hits = idx.nearest(&q42, 3, 16, 8);
        assert_eq!(hits[0].id, 42, "hits {hits:?}");
        assert!(hits[0].score > 0.999);
        assert_eq!(q42.len(), idx.dim());
    }

    #[test]
    fn same_text_nearby_beats_same_text_far_away() {
        let mut idx = GeoIndex::new(96);
        let mut feats = Vec::new();
        for i in 0..150u64 {
            let lon = 100.0 + (i as f64 * 0.7).sin() * 60.0;
            let lat = -20.0 + (i as f64 * 1.3).cos() * 30.0;
            feats.push(point(
                i,
                lon,
                lat,
                if i % 2 == 0 {
                    "substation"
                } else {
                    "wind turbine"
                },
            ));
        }
        idx.ingest(&collection(&feats)).unwrap();
        // Query: wind turbine text at Hobart. Compare the nearest turbine by location to the nearest far one.
        let q = idx
            .embed_query(&point(0, 147.3, -42.9, "wind turbine"))
            .unwrap();
        let hits = idx.nearest(&q, 20, 16, 4);
        let turbines: Vec<&Hit> = hits.iter().filter(|h| h.id % 2 == 1).collect();
        assert!(!turbines.is_empty());
        let top = idx.doc(turbines[0].id).unwrap();
        let d_top = ((top.lon - 147.3).powi(2) + (top.lat + 42.9).powi(2)).sqrt();
        let far = (0..150u64)
            .filter(|i| i % 2 == 1)
            .map(|i| idx.doc(i).unwrap())
            .map(|d| ((d.lon - 147.3).powi(2) + (d.lat + 42.9).powi(2)).sqrt())
            .fold(0.0_f64, f64::max);
        assert!(
            d_top < far,
            "top turbine {d_top:.1}° vs farthest turbine {far:.1}°"
        );
    }
}
