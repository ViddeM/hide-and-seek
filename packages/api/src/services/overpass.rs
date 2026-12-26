use std::collections::HashMap;

use serde::Deserialize;

use crate::types::{
    Point,
    area::Polygon,
    map_size::MapSize,
    transit::{TransitRoute, TransitRouteType, TransitStop},
};

const OVERPASS_MIRRORS: &[&str] = &[
    "https://overpass-api.de/api/interpreter",
    "https://overpass.kumi.systems/api/interpreter",
    "https://overpass.openstreetmap.ru/api/interpreter",
];

fn route_types_for_size(size: MapSize) -> &'static str {
    match size {
        MapSize::Small => "bus|tram|subway|trolleybus|monorail|light_rail|ferry|funicular",
        MapSize::Medium => "bus|tram|subway|trolleybus|light_rail|monorail|train|ferry",
        MapSize::Large => "train|ferry",
    }
}

fn parse_route_type(s: &str) -> Option<TransitRouteType> {
    match s {
        "bus" => Some(TransitRouteType::Bus),
        "tram" => Some(TransitRouteType::Tram),
        "subway" | "metro" => Some(TransitRouteType::Subway),
        "train" => Some(TransitRouteType::Train),
        "ferry" => Some(TransitRouteType::Ferry),
        "monorail" => Some(TransitRouteType::Monorail),
        "light_rail" => Some(TransitRouteType::LightRail),
        "trolleybus" => Some(TransitRouteType::Trolleybus),
        "funicular" => Some(TransitRouteType::Funicular),
        _ => None,
    }
}

fn point_in_polygon(point: &Point, polygon: &[Point]) -> bool {
    let n = polygon.len();
    if n < 3 {
        return false;
    }
    let mut inside = false;
    let mut j = n - 1;
    for i in 0..n {
        let xi = polygon[i].lng;
        let yi = polygon[i].lat;
        let xj = polygon[j].lng;
        let yj = polygon[j].lat;
        if ((yi > point.lat) != (yj > point.lat))
            && (point.lng < (xj - xi) * (point.lat - yi) / (yj - yi) + xi)
        {
            inside = !inside;
        }
        j = i;
    }
    inside
}

fn round5(v: f64) -> f64 {
    (v * 100_000.0).round() / 100_000.0
}

fn thin_segment(seg: Vec<Point>, max_pts: usize) -> Vec<Point> {
    if seg.len() <= max_pts {
        return seg;
    }
    let step = (seg.len() as f64 / max_pts as f64).ceil() as usize;
    let mut out: Vec<Point> = seg.iter().step_by(step).cloned().collect();
    if let Some(last) = seg.last()
        && out.last() != Some(last)
    {
        out.push(last.clone());
    }
    out
}

/// Geometry limits per route: (max_segments_per_route, max_pts_per_segment).
/// There is no route count cap — all matching routes are returned.
/// max_pts is a safety valve only; OSM rail geometry must be preserved to
/// avoid straight-line shortcuts across coastal water.
fn geometry_limits(_size: MapSize) -> (usize, usize) {
    (100, 2000)
}

fn build_poly_string(vertices: &[Point]) -> String {
    vertices
        .iter()
        .map(|p| format!("{} {}", p.lat, p.lng))
        .collect::<Vec<_>>()
        .join(" ")
}

fn urlencode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            b' ' => out.push('+'),
            b => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

// ── Overpass JSON response types ──────────────────────────────────────────────
// The query uses `out geom` so way geometry is embedded inline in relation
// members — no `>` expansion needed, which makes large areas feasible.

#[derive(Debug, Deserialize)]
struct OverpassResponse {
    elements: Vec<Element>,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Element {
    Node(NodeElement),
    Relation(RelationElement),
    // `out geom` never emits top-level Way elements; ignore any that appear
    #[serde(other)]
    Way,
}

#[derive(Debug, Deserialize)]
struct NodeElement {
    id: i64,
    lat: f64,
    lon: f64,
    #[serde(default)]
    tags: HashMap<String, String>,
}

#[derive(Debug, Deserialize)]
struct RelationElement {
    id: i64,
    tags: HashMap<String, String>,
    members: Vec<Member>,
}

#[derive(Debug, Deserialize)]
struct Member {
    #[serde(rename = "type")]
    member_type: String,
    #[serde(rename = "ref")]
    member_ref: i64,
    #[serde(default)]
    role: String,
    // Node members: lat/lon provided by `out geom`
    lat: Option<f64>,
    lon: Option<f64>,
    // Way members: inline geometry provided by `out geom`
    #[serde(default)]
    geometry: Vec<GeomPoint>,
}

#[derive(Debug, Deserialize)]
struct GeomPoint {
    lat: f64,
    lon: f64,
}

fn overpass_timeout_secs(size: MapSize) -> u64 {
    match size {
        MapSize::Small => 20,
        MapSize::Medium => 30,
        MapSize::Large => 120,
    }
}

pub async fn fetch_transit(
    size: MapSize,
    bounds: &Polygon,
) -> Result<Vec<TransitRoute>, anyhow::Error> {
    let poly_str = build_poly_string(&bounds.vertices);
    let types = route_types_for_size(size);
    let t = overpass_timeout_secs(size);

    // `out geom` embeds way geometry inline in relation members — no `>` expansion.
    // The stop sub-query fetches node body (tags + lat/lon) for name resolution.
    let query = format!(
        r#"[out:json][timeout:{t}];
(
  relation["type"="route"]["route"~"{types}"](poly:"{poly_str}");
)->.routes;
node(r.routes:"stop","stop_entry_only","stop_exit_only","platform","platform_entry_only","platform_exit_only");
out body;
.routes out geom;"#
    );

    let http_timeout = std::time::Duration::from_secs(t + 5);
    let client = reqwest::Client::builder()
        .timeout(http_timeout)
        .user_agent("hide-and-seek-game/1.0 (contact: vidar.magnusson@accenture.com)")
        .build()?;

    let body = format!("data={}", urlencode(&query));
    let mut last_err = anyhow::anyhow!("no Overpass mirrors configured");

    let response_text = 'mirrors: {
        for url in OVERPASS_MIRRORS {
            match client
                .post(*url)
                .body(body.clone())
                .header("Content-Type", "application/x-www-form-urlencoded")
                .send()
                .await
            {
                Ok(resp) => match resp.error_for_status() {
                    Ok(ok) => break 'mirrors ok.text().await?,
                    Err(e) => {
                        log::warn!("Overpass mirror {url} returned error: {e}");
                        last_err = e.into();
                    }
                },
                Err(e) => {
                    log::warn!("Overpass mirror {url} unreachable: {e}");
                    last_err = e.into();
                }
            }
        }
        return Err(last_err);
    };

    let overpass: OverpassResponse = serde_json::from_str(&response_text)?;

    // Nodes come from the stop sub-query (with name tags and lat/lon).
    // Relations carry inline geometry in member.geometry (way members) and
    // member.lat/lon (node members, also provided by out geom).
    let mut stop_nodes: HashMap<i64, NodeElement> = HashMap::new();
    let mut relations: Vec<RelationElement> = Vec::new();

    for element in overpass.elements {
        match element {
            Element::Node(n) => { stop_nodes.insert(n.id, n); }
            Element::Relation(r) => relations.push(r),
            Element::Way => {}
        }
    }

    let vertices = &bounds.vertices;
    let mut routes: Vec<TransitRoute> = Vec::new();

    // Threshold for connecting adjacent way endpoints (squared degrees).
    // Same OSM node → dist_sq = 0. Parallel tracks 3–5 m apart → dist_sq ≈ 2e-9.
    // 1e-10 accepts only genuine node-sharing connections.
    const SNAP_THRESHOLD: f64 = 1e-10;
    fn dist_sq(a: &Point, b: &Point) -> f64 {
        (a.lat - b.lat).powi(2) + (a.lng - b.lng).powi(2)
    }

    /// Squared distance in km². Corrects for longitude compression — plain
    /// squared-degree distance under-reaches east-west (at lat 45 a "5 km"
    /// radius is only 3.5 km wide), silently rejecting stations that are in range.
    fn dist_km_sq(a: &Point, b: &Point) -> f64 {
        let mid_lat = ((a.lat + b.lat) / 2.0).to_radians();
        let dlat = (a.lat - b.lat) * 111.32;
        let dlng = (a.lng - b.lng) * 111.32 * mid_lat.cos();
        dlat * dlat + dlng * dlng
    }

    let stop_roles = [
        "stop", "stop_entry_only", "stop_exit_only",
        "platform", "platform_entry_only", "platform_exit_only",
    ];

    for relation in relations {
        let route_tag = relation.tags.get("route").map(|s| s.as_str()).unwrap_or("");
        let Some(route_type) = parse_route_type(route_tag) else { continue; };

        let name = relation
            .tags.get("ref").or_else(|| relation.tags.get("name"))
            .cloned()
            .unwrap_or_else(|| format!("Route {}", relation.id));

        let long_name = relation
            .tags.get("name")
            .filter(|n| *n != &name)
            .cloned();

        let color = relation
            .tags.get("colour").or_else(|| relation.tags.get("color"))
            .cloned();

        // Collect stops: node members with stop roles.
        // `out geom` provides lat/lon on the member itself; names come from the
        // stop sub-query which returned full body for those nodes.
        let in_boundary_stops: Vec<TransitStop> = relation
            .members.iter()
            .filter(|m| m.member_type == "node" && stop_roles.contains(&m.role.as_str()))
            .filter_map(|m| {
                let (lat, lon) = match (m.lat, m.lon) {
                    (Some(la), Some(lo)) => (la, lo),
                    _ => {
                        // Fall back to the stop sub-query result if member lat/lon absent
                        let n = stop_nodes.get(&m.member_ref)?;
                        (n.lat, n.lon)
                    }
                };
                let pt = Point { lat, lng: lon };
                if !point_in_polygon(&pt, vertices) { return None; }
                // Prefer name from the stop sub-query (has tags); fall back to member inline tags.
                let stop_name = stop_nodes.get(&m.member_ref)
                    .and_then(|n| n.tags.get("name").cloned())
                    .unwrap_or_else(|| format!("Stop {}", m.member_ref));
                Some(TransitStop {
                    id: uuid::Uuid::new_v4(),
                    name: stop_name,
                    lat: round5(lat),
                    lng: round5(lon),
                })
            })
            .collect();

        if in_boundary_stops.len() < 2 { continue; }

        // Collect track-only way geometries, clipped to the boundary.
        // Ways entirely outside the boundary (e.g. tracks in another country)
        // are dropped so routes don't draw lines over the ocean.
        let track_roles = ["", "forward", "backward", "route"];
        let mut raw: Vec<Vec<Point>> = relation.members.iter()
            .filter(|m| m.member_type == "way" && track_roles.contains(&m.role.as_str()))
            .filter(|m| !m.geometry.is_empty())
            .filter_map(|m| {
                let pts: Vec<Point> = m.geometry.iter()
                    .map(|g| Point { lat: round5(g.lat), lng: round5(g.lon) })
                    .collect();
                // Drop the way entirely if no point falls inside the boundary.
                if pts.iter().any(|p| point_in_polygon(p, vertices)) {
                    Some(pts)
                } else {
                    None
                }
            })
            .collect();

        // Chain-building: repeatedly attach any remaining segment that shares an
        // endpoint with either end of the current chain (reversing if needed).
        // This handles out-of-order and reversed way members without zigzagging.
        let mut segments: Vec<Vec<Point>> = Vec::new();
        while !raw.is_empty() {
            let mut chain = raw.remove(0);
            let mut progress = true;
            while progress {
                progress = false;
                let mut i = 0;
                while i < raw.len() {
                    let seg_first = raw[i].first().unwrap().clone();
                    let seg_last  = raw[i].last().unwrap().clone();
                    let chain_end   = chain.last().unwrap().clone();
                    let chain_start = chain.first().unwrap().clone();

                    if dist_sq(&chain_end, &seg_first) < SNAP_THRESHOLD {
                        // seg attaches forward to chain end
                        let seg = raw.remove(i);
                        chain.extend_from_slice(&seg[1..]);
                    } else if dist_sq(&chain_end, &seg_last) < SNAP_THRESHOLD {
                        // seg attaches reversed to chain end
                        let mut seg = raw.remove(i);
                        seg.reverse();
                        chain.extend_from_slice(&seg[1..]);
                    } else if dist_sq(&chain_start, &seg_last) < SNAP_THRESHOLD {
                        // seg prepends forward to chain start
                        let seg = raw.remove(i);
                        let mut new_chain = seg;
                        new_chain.extend_from_slice(&chain[1..]);
                        chain = new_chain;
                    } else if dist_sq(&chain_start, &seg_first) < SNAP_THRESHOLD {
                        // seg prepends reversed to chain start
                        let mut seg = raw.remove(i);
                        seg.reverse();
                        seg.extend_from_slice(&chain[1..]);
                        chain = seg;
                    } else {
                        i += 1;
                        continue;
                    }
                    progress = true;
                }
            }
            segments.push(chain);
        }

        // Trim each chain back to its outermost station so track does not run on
        // past the last stop in the area. A chain end that abuts another chain of
        // the same route is a continuation, not a terminus — trimming it back to
        // the last station would punch a hole mid-route (EC 85 is split into two
        // chains at Bologna, and trimming both lost the Bologna–Verona leg).
        const STOP_NEAR_KM_SQ: f64 = 25.0; // station within 5 km counts as on-chain
        const JOIN_KM_SQ: f64 = 4.0; // chain ends within 2 km are the same route

        let (max_segs, max_pts) = geometry_limits(size);
        segments.truncate(max_segs);

        let chain_ends: Vec<(Point, Point)> = segments
            .iter()
            .map(|c| (c.first().unwrap().clone(), c.last().unwrap().clone()))
            .collect();
        let joins_another = |idx: usize, pt: &Point| -> bool {
            chain_ends.iter().enumerate().any(|(j, (start, end))| {
                j != idx
                    && (dist_km_sq(pt, start) < JOIN_KM_SQ || dist_km_sq(pt, end) < JOIN_KM_SQ)
            })
        };

        let waypoints: Vec<Vec<Point>> = segments
            .iter()
            .enumerate()
            .filter_map(|(ci, chain)| {
                let head_joins = joins_another(ci, chain.first().unwrap());
                let tail_joins = joins_another(ci, chain.last().unwrap());

                let indices: Vec<usize> = in_boundary_stops
                    .iter()
                    .filter_map(|stop| {
                        let sp = Point { lat: stop.lat, lng: stop.lng };
                        chain
                            .iter()
                            .enumerate()
                            .map(|(i, pt)| (i, dist_km_sq(pt, &sp)))
                            .min_by(|a, b| a.1.partial_cmp(&b.1).unwrap())
                            .filter(|(_, d)| *d < STOP_NEAR_KM_SQ)
                            .map(|(i, _)| i)
                    })
                    .collect();

                let (first, last) = if indices.is_empty() {
                    // No station on this chain: keep it only if it bridges two others.
                    if head_joins && tail_joins {
                        (0, chain.len() - 1)
                    } else {
                        return None;
                    }
                } else {
                    let lo = if head_joins { 0 } else { *indices.iter().min().unwrap() };
                    let hi = if tail_joins {
                        chain.len() - 1
                    } else {
                        *indices.iter().max().unwrap()
                    };
                    (lo, hi)
                };
                if last <= first {
                    return None;
                }
                Some(thin_segment(chain[first..=last].to_vec(), max_pts))
            })
            .collect();

        routes.push(TransitRoute {
            id: uuid::Uuid::new_v4(),
            name,
            long_name,
            route_type,
            color,
            waypoints,
            stops: in_boundary_stops,
        });
    }

    // Deduplicate bidirectional routes: OSM has separate relations for each
    // direction of the same service. The key includes the route's terminus pair,
    // stored order-independently so A->B matches its B->A counterpart while
    // unrelated lines stay apart. Name and type alone are not enough: many
    // Italian regionals share ref="R" (just "Regionale"), which would otherwise
    // collapse dozens of unrelated lines into a single route.
    // Termini are rounded to ~1.1 km so that opposite directions calling at
    // separate platform nodes of the same station still match.
    let terminus =
        |s: &TransitStop| ((s.lat * 100.0).round() as i64, (s.lng * 100.0).round() as i64);
    type RouteKey = (String, String, (i64, i64), (i64, i64));
    let mut seen: HashMap<RouteKey, usize> = HashMap::new();
    let mut merged: Vec<TransitRoute> = Vec::new();
    for route in routes {
        // Normalise semicolon-separated refs so "100;101" and "101;100" merge.
        let mut parts: Vec<&str> = route.name.split(';').map(str::trim).collect();
        parts.sort_unstable();
        let canonical_name = parts.join(";");
        // Guaranteed >=2 stops by the in_boundary_stops filter above.
        let (a, b) = (terminus(&route.stops[0]), terminus(route.stops.last().unwrap()));
        let (t1, t2) = if a <= b { (a, b) } else { (b, a) };
        let key = (canonical_name, format!("{:?}", route.route_type), t1, t2);
        if let Some(&idx) = seen.get(&key) {
            // Append this direction's waypoints and any new stops.
            let existing = &mut merged[idx];
            existing.waypoints.extend(route.waypoints);
            for stop in route.stops {
                let already = existing.stops.iter().any(|s| {
                    (s.lat - stop.lat).abs() < 0.001 && (s.lng - stop.lng).abs() < 0.001
                });
                if !already {
                    existing.stops.push(stop);
                }
            }
        } else {
            seen.insert(key, merged.len());
            merged.push(route);
        }
    }

    Ok(merged)
}
