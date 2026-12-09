use crate::{
    error::{ApiResult, AppError},
    ingest::classify,
    models::{https_url, validate_coordinates, City},
    routes::{admin::authorize, catalog::find_city},
    state::AppState,
};
use axum::{
    extract::{Path, State},
    http::HeaderMap,
    Json,
};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use sqlx::FromRow;
use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

const OVERPASS_ENDPOINTS: &[&str] = &[
    "https://overpass.openstreetmap.fr/api/interpreter",
    "https://overpass-api.de/api/interpreter",
];
const WIKIDATA_SPARQL_ENDPOINT: &str = "https://query.wikidata.org/sparql";
const NOMINATIM_ENDPOINT: &str = "https://nominatim.openstreetmap.org/search";
const WIKIPEDIA_API_ENDPOINT: &str = "https://id.wikipedia.org/w/api.php";
const PHOTON_ENDPOINT: &str = "https://photon.komoot.io/api/";

const OVERPASS_TIMEOUT_SECS: u64 = 12;
const WIKIDATA_TIMEOUT_SECS: u64 = 12;
const NOMINATIM_TIMEOUT_SECS: u64 = 8;
const MAX_SYNCED_PLACES: usize = 120;
const MAX_WIKI_LOOKUPS: usize = 6;
const MIN_HEALTHY_CANDIDATES: usize = 20;
const SYNC_USER_AGENT: &str = "NusaVela/1.0 (https://nusavela.com; contact@nusavela.com)";

#[derive(Deserialize)]
struct OverpassResponse {
    remark: Option<String>,
    #[serde(default)]
    elements: Vec<OverpassElement>,
}

#[derive(Deserialize)]
struct OverpassElement {
    #[serde(rename = "type")]
    osm_type: String,
    id: i64,
    lat: Option<f64>,
    lon: Option<f64>,
    center: Option<OverpassCenter>,
    #[serde(default)]
    tags: HashMap<String, String>,
}

#[derive(Deserialize)]
struct OverpassCenter {
    lat: f64,
    lon: f64,
}

#[derive(Deserialize)]
struct PhotonResponse {
    #[serde(default)]
    features: Vec<PhotonFeature>,
}

#[derive(Deserialize)]
struct PhotonFeature {
    geometry: PhotonGeometry,
    properties: PhotonProperties,
}

#[derive(Deserialize)]
struct PhotonGeometry {
    #[serde(default)]
    coordinates: Vec<f64>,
}

#[derive(Deserialize)]
struct PhotonProperties {
    osm_type: Option<String>,
    osm_id: Option<i64>,
    osm_key: Option<String>,
    osm_value: Option<String>,
    name: Option<String>,
    street: Option<String>,
    housenumber: Option<String>,
}

#[derive(Deserialize)]
struct NominatimResult {
    osm_type: Option<String>,
    osm_id: Option<i64>,
    lat: Option<String>,
    lon: Option<String>,
    category: Option<String>,
    #[serde(rename = "type")]
    place_type: Option<String>,
    name: Option<String>,
    display_name: Option<String>,
}

#[derive(Deserialize)]
struct WikidataResponse {
    results: Option<WikidataResults>,
}

#[derive(Deserialize)]
struct WikidataResults {
    #[serde(default)]
    bindings: Vec<HashMap<String, WikidataBinding>>,
}

#[derive(Deserialize)]
struct WikidataBinding {
    value: String,
}

#[derive(Deserialize)]
struct WikiGeoResponse {
    query: Option<WikiGeoQuery>,
}

#[derive(Deserialize)]
struct WikiGeoQuery {
    #[serde(default)]
    geosearch: Vec<WikiGeoItem>,
}

#[derive(Deserialize)]
struct WikiGeoItem {
    pageid: i64,
    title: String,
    lat: f64,
    lon: f64,
}

#[derive(Debug, Clone)]
struct SyncCandidate {
    osm_type: Option<String>,
    osm_id: Option<i64>,
    category_slug: &'static str,
    name: String,
    slug: String,
    address: Option<String>,
    latitude: f64,
    longitude: f64,
    phone: Option<String>,
    website_url: Option<String>,
    opening_hours: Option<String>,
    is_24_hours: bool,
    has_emergency: bool,
    description: Option<String>,
    image_url: Option<String>,
    db_source: &'static str,
    wiki_target: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CitySyncOutcome {
    pub city_id: String,
    pub city_slug: String,
    pub city_name: String,
    pub synced_places: usize,
    pub upstream_candidates: usize,
    pub sources_used: Vec<String>,
    pub attribution_sources: Vec<String>,
    pub previous_places: i64,
    pub total_active_places: i64,
    pub sync_count: i32,
    pub status: String,
    pub note: Option<String>,
}

#[derive(Debug, Serialize, FromRow)]
pub struct SyncQueueCity {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub tier: i16,
    pub sync_count: i32,
    pub last_synced_at: Option<DateTime<Utc>>,
    pub last_sync_status: Option<String>,
    pub last_sync_source: Option<String>,
    pub last_sync_error: Option<String>,
    pub active_places: i64,
}

#[derive(Debug, Serialize, FromRow)]
struct SyncSummaryRow {
    total_cities: i64,
    synced_cities: i64,
    never_synced_cities: i64,
    failed_cities: i64,
    min_sync_count: i32,
    max_sync_count: i32,
}

fn slug_base(value: &str) -> String {
    let base = deunicode::deunicode(value)
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|v| !v.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    if base.len() > 210 {
        base[..210].to_owned()
    } else {
        base
    }
}

fn make_slug(value: &str, osm_type: &str, osm_id: i64) -> String {
    let trimmed = slug_base(value);
    let type_prefix = match osm_type {
        "node" => "n",
        "way" => "w",
        "relation" => "r",
        _ => "x",
    };
    if trimmed.is_empty() {
        format!("poi-{type_prefix}{osm_id}")
    } else {
        format!("{trimmed}-{type_prefix}{osm_id}")
    }
}

fn make_external_slug(value: &str, prefix: &str, external_id: &str) -> String {
    let trimmed = slug_base(value);
    let clean_id: String = external_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(24)
        .collect::<String>()
        .to_ascii_lowercase();
    if trimmed.is_empty() {
        format!("{prefix}-{clean_id}")
    } else {
        format!("{trimmed}-{prefix}-{clean_id}")
    }
}

fn normalize_name_key(name: &str) -> String {
    deunicode::deunicode(name)
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let d_lat = (lat2 - lat1).to_radians();
    let d_lon = (lon2 - lon1).to_radians();
    let a = (d_lat / 2.0).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (d_lon / 2.0).sin().powi(2);
    6371.0 * 2.0 * a.sqrt().atan2((1.0 - a).sqrt())
}

fn upgrade_wikimedia_https(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix("http://commons.wikimedia.org/") {
        return https_url(&format!("https://commons.wikimedia.org/{rest}"));
    }
    if let Some(rest) = trimmed.strip_prefix("http://upload.wikimedia.org/") {
        return https_url(&format!("https://upload.wikimedia.org/{rest}"));
    }
    https_url(trimmed)
}

fn parse_wikipedia_target<'a>(
    wiki_tag: Option<&'a str>,
    fallback_title: &'a str,
) -> (&'a str, &'a str) {
    let Some(raw) = wiki_tag.map(str::trim).filter(|s| !s.is_empty()) else {
        return ("id", fallback_title);
    };
    if let Some((prefix, title)) = raw.split_once(':') {
        let valid_lang =
            (2..=3).contains(&prefix.len()) && prefix.bytes().all(|b| b.is_ascii_lowercase());
        if valid_lang && !title.trim().is_empty() {
            return (prefix, title.trim());
        }
    }
    ("id", raw)
}

fn encode_wiki_title(title: &str) -> String {
    title
        .trim()
        .bytes()
        .map(|b| {
            if b.is_ascii_alphanumeric() || b"-_.".contains(&b) {
                (b as char).to_string()
            } else if b == b' ' {
                "_".to_owned()
            } else {
                format!("%{:02X}", b)
            }
        })
        .collect()
}

async fn fetch_wikipedia_thumb_and_extract(
    client: &reqwest::Client,
    wiki_tag: Option<&str>,
    fallback_title: &str,
) -> (Option<String>, Option<String>) {
    let (lang, title) = parse_wikipedia_target(wiki_tag, fallback_title);
    let encoded = encode_wiki_title(title);
    let url = format!("https://{lang}.wikipedia.org/api/rest_v1/page/summary/{encoded}");
    let Ok(resp) = client
        .get(&url)
        .header("User-Agent", SYNC_USER_AGENT)
        .timeout(Duration::from_secs(3))
        .send()
        .await
    else {
        return (None, None);
    };
    if !resp.status().is_success() {
        return (None, None);
    }
    let Ok(v) = resp.json::<Value>().await else {
        return (None, None);
    };
    let thumb = v["thumbnail"]["source"].as_str().and_then(https_url);
    let extract = v["extract"]
        .as_str()
        .map(|s| s.chars().take(400).collect::<String>())
        .filter(|s| !s.is_empty());
    (thumb, extract)
}

fn build_overpass_query(lat: f64, lng: f64) -> String {
    format!(
        r#"[out:json][timeout:{OVERPASS_TIMEOUT_SECS}];
(
  nwr["tourism"~"^(attraction|museum|viewpoint|theme_park|zoo|gallery)$"]["name"](around:15000,{lat},{lng});
  nwr["historic"~"^(monument|memorial|castle|archaeological_site|ruins)$"]["name"](around:15000,{lat},{lng});
  nwr["natural"~"^(beach|waterfall|peak|hot_spring|cave_entrance)$"]["name"](around:15000,{lat},{lng});
  nwr["amenity"~"^(hospital|clinic|pharmacy|doctors|dentist|restaurant|cafe|fast_food|food_court|bus_station|ferry_terminal|townhall|police|fire_station|post_office)$"]["name"](around:12000,{lat},{lng});
  nwr["railway"~"^(station|halt)$"]["name"](around:15000,{lat},{lng});
  nwr["aeroway"="aerodrome"]["name"](around:25000,{lat},{lng});
);
out center tags 160;"#
    )
}

fn is_overpass_error_remark(remark: Option<&str>) -> bool {
    let Some(r) = remark else {
        return false;
    };
    let lower = r.to_ascii_lowercase();
    lower.contains("error") || lower.contains("timed out") || lower.contains("too many")
}

fn extract_address(tags: &HashMap<String, String>) -> Option<String> {
    tags.get("addr:full").cloned().or_else(|| {
        let street = tags.get("addr:street")?;
        let num = tags
            .get("addr:housenumber")
            .map(String::as_str)
            .unwrap_or("");
        Some(format!("{street} {num}").trim().to_owned())
    })
}

fn extract_medical_flags(
    tags: &HashMap<String, String>,
    cat_slug: &str,
    opening_hours: Option<&str>,
) -> (bool, bool) {
    let is_hospital =
        cat_slug == "rumah-sakit" && tags.get("amenity").map(String::as_str) == Some("hospital");
    let emergency_tag = tags.get("emergency").map(String::as_str);
    let has_emergency =
        emergency_tag == Some("yes") || (is_hospital && emergency_tag != Some("no"));
    let is_24_hours = opening_hours.is_some_and(|h| h.eq_ignore_ascii_case("24/7"))
        || (is_hospital && has_emergency);
    (is_24_hours, has_emergency)
}

fn overpass_element_to_candidate(el: OverpassElement) -> Option<SyncCandidate> {
    let name = el
        .tags
        .get("name:id")
        .or_else(|| el.tags.get("name"))
        .map(|s| s.trim().to_owned())
        .filter(|s| s.len() >= 2 && s.len() <= 250)?;

    let cat_slug = classify(&el.tags)?;
    let (lat, lon) = match (el.lat, el.lon, el.center) {
        (Some(a), Some(b), _) => (a, b),
        (_, _, Some(c)) => (c.lat, c.lon),
        _ => return None,
    };
    if validate_coordinates(lat, lon).is_err() {
        return None;
    }

    let osm_type = match el.osm_type.as_str() {
        "node" | "way" | "relation" => el.osm_type.clone(),
        _ => return None,
    };
    let slug = make_slug(&name, &osm_type, el.id);
    let opening_hours = el
        .tags
        .get("opening_hours")
        .map(|s| s.chars().take(255).collect::<String>());
    let (is_24_hours, has_emergency) =
        extract_medical_flags(&el.tags, cat_slug, opening_hours.as_deref());
    let wiki_target = el.tags.get("wikipedia").cloned().or_else(|| {
        el.tags
            .contains_key("wikidata")
            .then(|| format!("id:{name}"))
    });

    Some(SyncCandidate {
        osm_type: Some(osm_type),
        osm_id: Some(el.id),
        category_slug: cat_slug,
        name,
        slug,
        address: extract_address(&el.tags),
        latitude: lat,
        longitude: lon,
        phone: el
            .tags
            .get("phone")
            .or_else(|| el.tags.get("contact:phone"))
            .map(|s| s.chars().take(50).collect::<String>()),
        website_url: el
            .tags
            .get("website")
            .or_else(|| el.tags.get("contact:website"))
            .and_then(|u| https_url(u)),
        opening_hours,
        is_24_hours,
        has_emergency,
        description: el
            .tags
            .get("description:id")
            .or_else(|| el.tags.get("description"))
            .cloned(),
        image_url: el
            .tags
            .get("image")
            .and_then(|u| upgrade_wikimedia_https(u)),
        db_source: "osm",
        wiki_target,
    })
}

async fn fetch_overpass_candidates(
    client: &reqwest::Client,
    city_lat: f64,
    city_lng: f64,
) -> Option<(Vec<SyncCandidate>, &'static str)> {
    let query = build_overpass_query(city_lat, city_lng);
    for &endpoint in OVERPASS_ENDPOINTS {
        let response = client
            .post(endpoint)
            .header("User-Agent", SYNC_USER_AGENT)
            .form(&[("data", query.as_str())])
            .timeout(Duration::from_secs(OVERPASS_TIMEOUT_SECS))
            .send()
            .await;

        let resp = match response.and_then(|r| r.error_for_status()) {
            Ok(r) => r,
            Err(err) => {
                tracing::warn!(endpoint, error = %err, "Overpass request failed");
                continue;
            }
        };

        let parsed = match resp.json::<OverpassResponse>().await {
            Ok(p) => p,
            Err(err) => {
                tracing::warn!(endpoint, error = %err, "Overpass returned invalid JSON");
                continue;
            }
        };

        if parsed.elements.is_empty() && is_overpass_error_remark(parsed.remark.as_deref()) {
            tracing::warn!(
                endpoint,
                remark = parsed.remark.as_deref().unwrap_or(""),
                "Overpass reported runtime error"
            );
            continue;
        }

        let candidates = parsed
            .elements
            .into_iter()
            .filter_map(overpass_element_to_candidate)
            .collect();
        return Some((candidates, endpoint));
    }
    None
}

fn classify_wikidata_instance(qid: &str) -> Option<&'static str> {
    match qid {
        "Q570116" | "Q33506" | "Q4989906" | "Q839954" | "Q23413" | "Q40080" | "Q34038"
        | "Q8502" | "Q22698" | "Q46169" | "Q43501" | "Q207694" | "Q44539" | "Q32815" | "Q16970"
        | "Q1785071" | "Q23397" | "Q35509" | "Q194195" => Some("wisata"),
        "Q16917" | "Q1774898" | "Q13107184" => Some("rumah-sakit"),
        "Q11707" | "Q30022" | "Q132510" => Some("kuliner"),
        "Q55488" | "Q1248784" | "Q928830" | "Q44782" | "Q494829" => Some("transportasi"),
        "Q35535" | "Q1195942" | "Q35054" | "Q25550691" => Some("layanan-publik"),
        _ => None,
    }
}

fn extract_wikidata_qid(uri_or_id: &str) -> Option<&str> {
    let qid = uri_or_id.rsplit('/').next().unwrap_or(uri_or_id).trim();
    if qid.starts_with('Q') && qid.len() > 1 && qid[1..].bytes().all(|b| b.is_ascii_digit()) {
        Some(qid)
    } else {
        None
    }
}

fn parse_wkt_point(wkt: &str) -> Option<(f64, f64)> {
    let inner = wkt
        .trim()
        .strip_prefix("Point(")
        .and_then(|s| s.strip_suffix(')'))?;
    let mut parts = inner.split_whitespace();
    let lon: f64 = parts.next()?.parse().ok()?;
    let lat: f64 = parts.next()?.parse().ok()?;
    validate_coordinates(lat, lon).ok()?;
    Some((lat, lon))
}

fn is_unlabeled_qid(name: &str) -> bool {
    name.starts_with('Q') && name.len() > 1 && name[1..].bytes().all(|b| b.is_ascii_digit())
}

fn wikidata_binding_to_candidate(row: &HashMap<String, WikidataBinding>) -> Option<SyncCandidate> {
    let item_qid = extract_wikidata_qid(&row.get("item")?.value)?;
    let instance_qid = extract_wikidata_qid(&row.get("instance")?.value)?;
    let cat_slug = classify_wikidata_instance(instance_qid)?;
    let name = row.get("itemLabel")?.value.trim().to_owned();
    if name.len() < 2 || name.len() > 250 || is_unlabeled_qid(&name) {
        return None;
    }

    let (lat, lon) = parse_wkt_point(&row.get("coord")?.value)?;
    let osm_node = row
        .get("osmNode")
        .and_then(|b| b.value.trim().parse::<i64>().ok())
        .filter(|&id| id > 0);
    let osm_way = row
        .get("osmWay")
        .and_then(|b| b.value.trim().parse::<i64>().ok())
        .filter(|&id| id > 0);

    let (osm_type, osm_id, slug, db_source) = if let Some(id) = osm_node {
        (
            Some("node".to_owned()),
            Some(id),
            make_slug(&name, "node", id),
            "osm",
        )
    } else if let Some(id) = osm_way {
        (
            Some("way".to_owned()),
            Some(id),
            make_slug(&name, "way", id),
            "osm",
        )
    } else {
        (
            None,
            None,
            make_external_slug(&name, "wd", item_qid),
            "partner",
        )
    };

    let is_hospital = instance_qid == "Q16917";
    let description = row
        .get("itemDescription")
        .map(|b| b.value.trim().chars().take(400).collect::<String>())
        .filter(|s| !s.is_empty());
    let image_url = row
        .get("image")
        .and_then(|b| upgrade_wikimedia_https(&b.value));
    let website_url = row.get("website").and_then(|b| https_url(&b.value));
    let phone = row
        .get("phone")
        .map(|b| b.value.trim().chars().take(50).collect::<String>())
        .filter(|s| !s.is_empty());

    Some(SyncCandidate {
        osm_type,
        osm_id,
        category_slug: cat_slug,
        name: name.clone(),
        slug,
        address: None,
        latitude: lat,
        longitude: lon,
        phone,
        website_url,
        opening_hours: None,
        is_24_hours: is_hospital,
        has_emergency: is_hospital,
        description,
        image_url,
        db_source,
        wiki_target: Some(format!("id:{name}")),
    })
}

async fn fetch_wikidata_candidates(
    client: &reqwest::Client,
    city_lat: f64,
    city_lng: f64,
) -> Option<Vec<SyncCandidate>> {
    let sparql = format!(
        r#"SELECT DISTINCT ?item ?itemLabel ?itemDescription ?coord ?instance ?image ?website ?phone ?osmNode ?osmWay WHERE {{
  SERVICE wikibase:around {{
    ?item wdt:P625 ?coord .
    bd:serviceParam wikibase:center "Point({city_lng} {city_lat})"^^geo:wktLiteral .
    bd:serviceParam wikibase:radius "15" .
  }}
  ?item wdt:P31 ?instance .
  VALUES ?instance {{
    wd:Q570116 wd:Q33506 wd:Q4989906 wd:Q839954 wd:Q23413 wd:Q40080 wd:Q34038 wd:Q8502
    wd:Q22698 wd:Q46169 wd:Q43501 wd:Q207694 wd:Q44539 wd:Q32815 wd:Q16970 wd:Q1785071
    wd:Q23397 wd:Q35509 wd:Q194195
    wd:Q16917 wd:Q1774898 wd:Q13107184
    wd:Q11707 wd:Q30022 wd:Q132510
    wd:Q55488 wd:Q1248784 wd:Q928830 wd:Q44782 wd:Q494829
    wd:Q35535 wd:Q1195942 wd:Q35054 wd:Q25550691
  }}
  OPTIONAL {{ ?item wdt:P18 ?image . }}
  OPTIONAL {{ ?item wdt:P856 ?website . }}
  OPTIONAL {{ ?item wdt:P1329 ?phone . }}
  OPTIONAL {{ ?item wdt:P11693 ?osmNode . }}
  OPTIONAL {{ ?item wdt:P10689 ?osmWay . }}
  SERVICE wikibase:label {{ bd:serviceParam wikibase:language "id,en". }}
}}
LIMIT 100"#
    );

    let resp = client
        .post(WIKIDATA_SPARQL_ENDPOINT)
        .header("User-Agent", SYNC_USER_AGENT)
        .header("Accept", "application/sparql-results+json")
        .form(&[("query", sparql.as_str())])
        .timeout(Duration::from_secs(WIKIDATA_TIMEOUT_SECS))
        .send()
        .await
        .and_then(|r| r.error_for_status());

    let ok_resp = match resp {
        Ok(r) => r,
        Err(err) => {
            tracing::warn!(error = %err, "Wikidata SPARQL request failed");
            return None;
        }
    };

    let parsed = match ok_resp.json::<WikidataResponse>().await {
        Ok(p) => p,
        Err(err) => {
            tracing::warn!(error = %err, "Wikidata returned invalid JSON");
            return None;
        }
    };

    let bindings = parsed.results.map(|r| r.bindings).unwrap_or_default();
    Some(
        bindings
            .iter()
            .filter_map(wikidata_binding_to_candidate)
            .collect(),
    )
}

fn nominatim_result_to_candidate(
    item: NominatimResult,
    city_lat: f64,
    city_lng: f64,
) -> Option<SyncCandidate> {
    let osm_type = match item.osm_type.as_deref()? {
        "node" | "way" | "relation" => item.osm_type?.clone(),
        _ => return None,
    };
    let osm_id = item.osm_id.filter(|&id| id > 0)?;
    let lat = item.lat.as_deref()?.parse::<f64>().ok()?;
    let lon = item.lon.as_deref()?.parse::<f64>().ok()?;
    if validate_coordinates(lat, lon).is_err() || haversine_km(city_lat, city_lng, lat, lon) > 25.0
    {
        return None;
    }

    let name = item
        .name
        .as_deref()
        .map(str::trim)
        .filter(|s| s.len() >= 2 && s.len() <= 250)
        .map(str::to_owned)?;
    let key = item.category?;
    let val = item.place_type?;
    let mut tags = HashMap::new();
    tags.insert(key, val);
    let cat_slug = classify(&tags)?;

    let address = item.display_name.as_deref().and_then(|d| {
        let trimmed = d.trim();
        let stripped = trimmed
            .strip_prefix(&name)
            .and_then(|rest| rest.trim_start().strip_prefix(','))
            .unwrap_or(trimmed)
            .trim();
        (!stripped.is_empty()).then(|| stripped.chars().take(500).collect())
    });
    let (is_24_hours, has_emergency) = extract_medical_flags(&tags, cat_slug, None);

    Some(SyncCandidate {
        osm_type: Some(osm_type.clone()),
        osm_id: Some(osm_id),
        category_slug: cat_slug,
        slug: make_slug(&name, &osm_type, osm_id),
        name,
        address,
        latitude: lat,
        longitude: lon,
        phone: None,
        website_url: None,
        opening_hours: None,
        is_24_hours,
        has_emergency,
        description: None,
        image_url: None,
        db_source: "osm",
        wiki_target: None,
    })
}

async fn fetch_nominatim_candidates(
    client: &reqwest::Client,
    city_lat: f64,
    city_lng: f64,
) -> Option<Vec<SyncCandidate>> {
    let viewbox = format!(
        "{:.4},{:.4},{:.4},{:.4}",
        city_lng - 0.15,
        city_lat - 0.15,
        city_lng + 0.15,
        city_lat + 0.15
    );
    let queries = ["hospital", "puskesmas", "restaurant", "station", "museum"];
    let mut candidates = Vec::new();
    let mut any_ok = false;

    for (idx, term) in queries.iter().enumerate() {
        if idx > 0 {
            // Respect OSM Nominatim 1 request/second policy.
            tokio::time::sleep(Duration::from_millis(1100)).await;
        }
        let resp = client
            .get(NOMINATIM_ENDPOINT)
            .query(&[
                ("format", "jsonv2"),
                ("q", *term),
                ("viewbox", viewbox.as_str()),
                ("bounded", "1"),
                ("limit", "20"),
            ])
            .header("User-Agent", SYNC_USER_AGENT)
            .timeout(Duration::from_secs(NOMINATIM_TIMEOUT_SECS))
            .send()
            .await
            .and_then(|r| r.error_for_status());

        let Ok(ok_resp) = resp else {
            continue;
        };
        let Ok(rows) = ok_resp.json::<Vec<NominatimResult>>().await else {
            continue;
        };
        any_ok = true;
        for row in rows {
            if let Some(c) = nominatim_result_to_candidate(row, city_lat, city_lng) {
                candidates.push(c);
            }
        }
    }

    any_ok.then_some(candidates)
}

fn classify_wikipedia_landmark(title: &str) -> Option<&'static str> {
    let lower = title.to_ascii_lowercase();
    if lower.contains("rumah sakit") || lower.starts_with("rsud ") || lower.starts_with("rs ") {
        Some("rumah-sakit")
    } else if lower.contains("stasiun ")
        || lower.contains("bandar udara")
        || lower.contains("bandara ")
        || lower.contains("pelabuhan ")
        || lower.contains("terminal ")
    {
        Some("transportasi")
    } else if [
        "candi ",
        "museum ",
        "monumen ",
        "tugu ",
        "pantai ",
        "air terjun ",
        "gunung ",
        "danau ",
        "taman nasional",
        "kebun raya",
        "benteng ",
        "gua ",
        "alun-alun",
        "masjid agung",
        "masjid raya",
        "pura ",
    ]
    .iter()
    .any(|kw| lower.contains(kw))
    {
        Some("wisata")
    } else {
        None
    }
}

async fn fetch_wikipedia_geosearch_candidates(
    client: &reqwest::Client,
    city_lat: f64,
    city_lng: f64,
) -> Option<Vec<SyncCandidate>> {
    let gscoord = format!("{city_lat:.6}|{city_lng:.6}");
    let resp = client
        .get(WIKIPEDIA_API_ENDPOINT)
        .query(&[
            ("action", "query"),
            ("list", "geosearch"),
            ("gscoord", gscoord.as_str()),
            ("gsradius", "10000"),
            ("gslimit", "40"),
            ("format", "json"),
        ])
        .header("User-Agent", SYNC_USER_AGENT)
        .timeout(Duration::from_secs(6))
        .send()
        .await
        .and_then(|r| r.error_for_status())
        .ok()?;

    let parsed = resp.json::<WikiGeoResponse>().await.ok()?;
    let items = parsed.query.map(|q| q.geosearch).unwrap_or_default();
    let candidates = items
        .into_iter()
        .filter_map(|item| {
            let cat_slug = classify_wikipedia_landmark(&item.title)?;
            validate_coordinates(item.lat, item.lon).ok()?;
            let id_str = item.pageid.to_string();
            let slug = make_external_slug(&item.title, "wp", &id_str);
            let is_hospital = cat_slug == "rumah-sakit";
            Some(SyncCandidate {
                osm_type: None,
                osm_id: None,
                category_slug: cat_slug,
                name: item.title.clone(),
                slug,
                address: None,
                latitude: item.lat,
                longitude: item.lon,
                phone: None,
                website_url: None,
                opening_hours: None,
                is_24_hours: is_hospital,
                has_emergency: is_hospital,
                description: None,
                image_url: None,
                db_source: "partner",
                wiki_target: Some(format!("id:{}", item.title)),
            })
        })
        .collect();
    Some(candidates)
}

fn photon_feature_to_candidate(
    feature: PhotonFeature,
    city_lat: f64,
    city_lng: f64,
) -> Option<SyncCandidate> {
    let lon = *feature.geometry.coordinates.first()?;
    let lat = *feature.geometry.coordinates.get(1)?;
    if validate_coordinates(lat, lon).is_err() || haversine_km(city_lat, city_lng, lat, lon) > 25.0
    {
        return None;
    }
    let osm_type = match feature.properties.osm_type.as_deref()? {
        "N" => "node",
        "W" => "way",
        "R" => "relation",
        _ => return None,
    }
    .to_owned();
    let id = feature.properties.osm_id.filter(|&v| v > 0)?;
    let name = feature.properties.name?.trim().to_owned();
    let key = feature.properties.osm_key?;
    let val = feature.properties.osm_value?;

    let mut tags = HashMap::new();
    tags.insert("name".to_owned(), name);
    tags.insert(key, val);
    if let Some(street) = feature.properties.street.filter(|s| !s.trim().is_empty()) {
        tags.insert("addr:street".to_owned(), street);
    }
    if let Some(num) = feature
        .properties
        .housenumber
        .filter(|s| !s.trim().is_empty())
    {
        tags.insert("addr:housenumber".to_owned(), num);
    }

    overpass_element_to_candidate(OverpassElement {
        osm_type,
        id,
        lat: Some(lat),
        lon: Some(lon),
        center: None,
        tags,
    })
}

async fn fetch_photon_fallback_candidates(
    client: &reqwest::Client,
    city_short_name: &str,
    city_lat: f64,
    city_lng: f64,
) -> Option<Vec<SyncCandidate>> {
    // Broad POI keywords ensure places without the city name in their title are still discovered.
    let tag_queries = [
        ("tourism", "Wisata"),
        ("amenity:hospital", "Rumah Sakit"),
        ("amenity:restaurant", "Restoran"),
        ("amenity:bus_station", "Terminal"),
        ("railway:station", "Stasiun"),
        ("tourism", city_short_name),
    ];

    let mut join_set = tokio::task::JoinSet::new();
    let lat_str = city_lat.to_string();
    let lng_str = city_lng.to_string();

    for (osm_tag, q) in tag_queries {
        let client = client.clone();
        let q = q.to_owned();
        let lat_s = lat_str.clone();
        let lng_s = lng_str.clone();
        join_set.spawn(async move {
            client
                .get(PHOTON_ENDPOINT)
                .query(&[
                    ("q", q.as_str()),
                    ("osm_tag", osm_tag),
                    ("lat", lat_s.as_str()),
                    ("lon", lng_s.as_str()),
                    ("limit", "20"),
                ])
                .header("User-Agent", SYNC_USER_AGENT)
                .timeout(Duration::from_secs(6))
                .send()
                .await
        });
    }

    let mut candidates = Vec::new();
    let mut any_ok = false;

    while let Some(joined) = join_set.join_next().await {
        let Ok(resp) = joined else {
            continue;
        };
        let Ok(ok_resp) = resp.and_then(|r| r.error_for_status()) else {
            continue;
        };
        let Ok(parsed) = ok_resp.json::<PhotonResponse>().await else {
            continue;
        };
        any_ok = true;
        for f in parsed.features {
            if let Some(c) = photon_feature_to_candidate(f, city_lat, city_lng) {
                candidates.push(c);
            }
        }
    }

    any_ok.then_some(candidates)
}

fn merge_candidates(incoming: Vec<SyncCandidate>, merged: &mut Vec<SyncCandidate>) {
    let mut osm_index: HashMap<(String, i64), usize> = HashMap::new();
    let mut name_index: HashMap<(&'static str, String), usize> = HashMap::new();

    for (idx, c) in merged.iter().enumerate() {
        if let (Some(t), Some(id)) = (&c.osm_type, c.osm_id) {
            osm_index.insert((t.clone(), id), idx);
        }
        name_index.insert((c.category_slug, normalize_name_key(&c.name)), idx);
    }

    for item in incoming {
        if let (Some(t), Some(id)) = (&item.osm_type, item.osm_id) {
            if let Some(&idx) = osm_index.get(&(t.clone(), id)) {
                enrich_existing_candidate(&mut merged[idx], &item);
                continue;
            }
        }
        let key = (item.category_slug, normalize_name_key(&item.name));
        if let Some(&idx) = name_index.get(&key) {
            if haversine_km(
                merged[idx].latitude,
                merged[idx].longitude,
                item.latitude,
                item.longitude,
            ) < 0.5
            {
                enrich_existing_candidate(&mut merged[idx], &item);
                continue;
            }
        }

        let new_idx = merged.len();
        if let (Some(t), Some(id)) = (&item.osm_type, item.osm_id) {
            osm_index.insert((t.clone(), id), new_idx);
        }
        name_index.insert(key, new_idx);
        merged.push(item);
    }
}

fn enrich_existing_candidate(target: &mut SyncCandidate, extra: &SyncCandidate) {
    if target.address.is_none() {
        target.address = extra.address.clone();
    }
    if target.phone.is_none() {
        target.phone = extra.phone.clone();
    }
    if target.website_url.is_none() {
        target.website_url = extra.website_url.clone();
    }
    if target.description.is_none() {
        target.description = extra.description.clone();
    }
    if target.image_url.is_none() {
        target.image_url = extra.image_url.clone();
    }
    if target.wiki_target.is_none() {
        target.wiki_target = extra.wiki_target.clone();
    }
}

async fn upsert_candidate(
    pool: &sqlx::PgPool,
    city_id: &str,
    cat_id: i32,
    c: &SyncCandidate,
) -> Result<u64, sqlx::Error> {
    if let (Some(osm_type), Some(osm_id)) = (&c.osm_type, c.osm_id) {
        let done = sqlx::query(
            r#"INSERT INTO places(
                osm_type, osm_id, city_id, category_id, name, slug, address,
                latitude, longitude, phone, website_url, opening_hours, is_24_hours, has_emergency,
                description, image_url, is_verified, source, city_assignment, is_active, last_verified_at
            ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,true,'osm','nearest_centroid',true,now())
            ON CONFLICT (osm_type, osm_id) DO UPDATE SET
                city_id = EXCLUDED.city_id,
                category_id = EXCLUDED.category_id,
                name = EXCLUDED.name,
                latitude = EXCLUDED.latitude,
                longitude = EXCLUDED.longitude,
                address = COALESCE(EXCLUDED.address, places.address),
                phone = COALESCE(EXCLUDED.phone, places.phone),
                website_url = COALESCE(EXCLUDED.website_url, places.website_url),
                opening_hours = COALESCE(EXCLUDED.opening_hours, places.opening_hours),
                is_24_hours = EXCLUDED.is_24_hours,
                has_emergency = EXCLUDED.has_emergency,
                description = COALESCE(EXCLUDED.description, places.description),
                image_url = COALESCE(EXCLUDED.image_url, places.image_url),
                is_active = true,
                last_verified_at = now(),
                updated_at = now()
            WHERE places.source = 'osm'"#,
        )
        .bind(osm_type)
        .bind(osm_id)
        .bind(city_id)
        .bind(cat_id)
        .bind(&c.name)
        .bind(&c.slug)
        .bind(&c.address)
        .bind(c.latitude)
        .bind(c.longitude)
        .bind(&c.phone)
        .bind(&c.website_url)
        .bind(&c.opening_hours)
        .bind(c.is_24_hours)
        .bind(c.has_emergency)
        .bind(&c.description)
        .bind(&c.image_url)
        .execute(pool)
        .await?;
        Ok(done.rows_affected())
    } else {
        let done = sqlx::query(
            r#"INSERT INTO places(
                city_id, category_id, name, slug, address,
                latitude, longitude, phone, website_url, opening_hours, is_24_hours, has_emergency,
                description, image_url, is_verified, source, city_assignment, is_active, last_verified_at
            ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,true,$15,'nearest_centroid',true,now())
            ON CONFLICT (city_id, slug) DO UPDATE SET
                category_id = EXCLUDED.category_id,
                name = EXCLUDED.name,
                latitude = EXCLUDED.latitude,
                longitude = EXCLUDED.longitude,
                address = COALESCE(EXCLUDED.address, places.address),
                phone = COALESCE(EXCLUDED.phone, places.phone),
                website_url = COALESCE(EXCLUDED.website_url, places.website_url),
                opening_hours = COALESCE(EXCLUDED.opening_hours, places.opening_hours),
                is_24_hours = EXCLUDED.is_24_hours OR places.is_24_hours,
                has_emergency = EXCLUDED.has_emergency OR places.has_emergency,
                description = COALESCE(EXCLUDED.description, places.description),
                image_url = COALESCE(EXCLUDED.image_url, places.image_url),
                is_active = true,
                last_verified_at = now(),
                updated_at = now()
            WHERE places.source IN ('partner', 'osm')"#,
        )
        .bind(city_id)
        .bind(cat_id)
        .bind(&c.name)
        .bind(&c.slug)
        .bind(&c.address)
        .bind(c.latitude)
        .bind(c.longitude)
        .bind(&c.phone)
        .bind(&c.website_url)
        .bind(&c.opening_hours)
        .bind(c.is_24_hours)
        .bind(c.has_emergency)
        .bind(&c.description)
        .bind(&c.image_url)
        .bind(c.db_source)
        .execute(pool)
        .await?;
        Ok(done.rows_affected())
    }
}

async fn record_city_sync_state(
    pool: &sqlx::PgPool,
    city_id: &str,
    status: &str,
    source_summary: Option<&str>,
    error_message: Option<&str>,
) -> Result<i32, sqlx::Error> {
    sqlx::query_scalar(
        r#"UPDATE cities
           SET sync_count = sync_count + 1,
               last_synced_at = now(),
               last_sync_status = $2,
               last_sync_source = $3,
               last_sync_error = $4,
               updated_at = now()
           WHERE id = $1
           RETURNING sync_count"#,
    )
    .bind(city_id)
    .bind(status)
    .bind(source_summary)
    .bind(error_message)
    .fetch_one(pool)
    .await
}

pub async fn sync_city_record(s: &AppState, city: &City) -> Result<CitySyncOutcome, AppError> {
    let existing_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM places WHERE city_id = $1 AND is_active")
            .bind(&city.id)
            .fetch_one(&s.pool)
            .await?;

    let (overpass_res, wikidata_res) = tokio::join!(
        fetch_overpass_candidates(&s.client, city.latitude, city.longitude),
        fetch_wikidata_candidates(&s.client, city.latitude, city.longitude)
    );

    let mut merged: Vec<SyncCandidate> = Vec::new();
    let mut sources_used: Vec<String> = Vec::new();
    let mut attributions: HashSet<String> = HashSet::new();
    let mut any_upstream_ok = false;

    if let Some((items, endpoint)) = overpass_res {
        any_upstream_ok = true;
        sources_used.push(endpoint.to_owned());
        attributions.insert("OpenStreetMap Overpass API (ODbL)".to_owned());
        merge_candidates(items, &mut merged);
    }

    if let Some(items) = wikidata_res {
        any_upstream_ok = true;
        sources_used.push(WIKIDATA_SPARQL_ENDPOINT.to_owned());
        attributions.insert("Wikidata SPARQL (CC0 1.0)".to_owned());
        merge_candidates(items, &mut merged);
    }

    if merged.len() < MIN_HEALTHY_CANDIDATES {
        if let Some(items) =
            fetch_nominatim_candidates(&s.client, city.latitude, city.longitude).await
        {
            any_upstream_ok = true;
            sources_used.push(NOMINATIM_ENDPOINT.to_owned());
            attributions.insert("OpenStreetMap Nominatim (ODbL)".to_owned());
            merge_candidates(items, &mut merged);
        }
    }

    if merged.len() < 25 {
        if let Some(items) =
            fetch_wikipedia_geosearch_candidates(&s.client, city.latitude, city.longitude).await
        {
            any_upstream_ok = true;
            if !items.is_empty() {
                sources_used.push(WIKIPEDIA_API_ENDPOINT.to_owned());
                attributions.insert("Wikipedia ID Geosearch (CC BY-SA)".to_owned());
                merge_candidates(items, &mut merged);
            }
        }
    }

    if !any_upstream_ok || merged.len() < 5 {
        if let Some(items) = fetch_photon_fallback_candidates(
            &s.client,
            &city.short_name,
            city.latitude,
            city.longitude,
        )
        .await
        {
            any_upstream_ok = true;
            sources_used.push(PHOTON_ENDPOINT.to_owned());
            attributions.insert("Photon OSM Search API (ODbL)".to_owned());
            merge_candidates(items, &mut merged);
        }
    }

    if !any_upstream_ok {
        let err_msg = "All upstream open-source POI providers failed or timed out";
        let _ = record_city_sync_state(&s.pool, &city.id, "failed", None, Some(err_msg)).await;
        return Err(AppError::Unavailable);
    }

    let upstream_candidates = merged.len();
    let cat_rows: Vec<(String, i32)> = sqlx::query_as("SELECT slug, id FROM categories")
        .fetch_all(&s.pool)
        .await?;
    let cat_map: HashMap<String, i32> = cat_rows.into_iter().collect();

    let mut synced = 0_usize;
    let mut wiki_lookups = 0_usize;

    for mut c in merged {
        let Some(&cat_id) = cat_map.get(c.category_slug) else {
            continue;
        };

        if c.category_slug == "wisata"
            && (c.image_url.is_none() || c.description.is_none())
            && wiki_lookups < MAX_WIKI_LOOKUPS
        {
            if let Some(wiki_ref) = c.wiki_target.clone() {
                wiki_lookups += 1;
                let (w_img, w_desc) =
                    fetch_wikipedia_thumb_and_extract(&s.client, Some(&wiki_ref), &c.name).await;
                if c.image_url.is_none() {
                    c.image_url = w_img;
                }
                if c.description.is_none() {
                    c.description = w_desc;
                }
            }
        }

        match upsert_candidate(&s.pool, &city.id, cat_id, &c).await {
            Ok(affected) => {
                if affected > 0 {
                    synced += 1;
                }
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    slug = %c.slug,
                    city_id = %city.id,
                    "Failed to upsert multi-source place"
                );
            }
        }
        if synced >= MAX_SYNCED_PLACES {
            break;
        }
    }

    let final_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM places WHERE city_id = $1 AND is_active")
            .bind(&city.id)
            .fetch_one(&s.pool)
            .await?;

    let status = if synced > 0 { "success" } else { "empty" };
    let mut attribution_sources: Vec<String> = attributions.into_iter().collect();
    attribution_sources.sort();
    let source_summary = sources_used.join(", ");
    let sync_count =
        record_city_sync_state(&s.pool, &city.id, status, Some(&source_summary), None).await?;

    let note = (synced == 0).then(|| {
        format!(
            "Upstream sources ({source_summary}) returned {upstream_candidates} candidates, 0 new/updated places for ({:.4}, {:.4})",
            city.latitude, city.longitude
        )
    });

    Ok(CitySyncOutcome {
        city_id: city.id.clone(),
        city_slug: city.slug.clone(),
        city_name: city.name.clone(),
        synced_places: synced,
        upstream_candidates,
        sources_used,
        attribution_sources,
        previous_places: existing_count,
        total_active_places: final_count,
        sync_count,
        status: status.to_owned(),
        note,
    })
}

pub async fn admin_sync_city(
    State(s): State<AppState>,
    headers: HeaderMap,
    Path(slug): Path<String>,
) -> ApiResult<CitySyncOutcome> {
    let admin = authorize(&s, &headers)?;
    let city = find_city(&s.pool, &slug).await?;
    let outcome = sync_city_record(&s, &city).await?;

    sqlx::query(
        "INSERT INTO admin_audit(actor, action, target_id, detail) VALUES($1, 'sync_city', $2, $3)",
    )
    .bind(&admin.sub)
    .bind(uuid::Uuid::new_v4())
    .bind(json!({
        "city_id": city.id,
        "city_slug": city.slug,
        "synced_places": outcome.synced_places,
        "sync_count": outcome.sync_count,
        "sources_used": outcome.sources_used,
    }))
    .execute(&s.pool)
    .await?;

    Ok(Json(outcome))
}

pub async fn admin_sync_status(State(s): State<AppState>, headers: HeaderMap) -> ApiResult<Value> {
    authorize(&s, &headers)?;

    let summary: SyncSummaryRow = sqlx::query_as(
        r#"SELECT
               count(*) AS total_cities,
               count(*) FILTER (WHERE sync_count > 0) AS synced_cities,
               count(*) FILTER (WHERE sync_count = 0) AS never_synced_cities,
               count(*) FILTER (WHERE last_sync_status = 'failed') AS failed_cities,
               COALESCE(min(sync_count), 0) AS min_sync_count,
               COALESCE(max(sync_count), 0) AS max_sync_count
           FROM cities
           WHERE is_active"#,
    )
    .fetch_one(&s.pool)
    .await?;

    let queue: Vec<SyncQueueCity> = sqlx::query_as(
        r#"SELECT
               c.id,
               c.name,
               c.slug,
               c.tier,
               c.sync_count,
               c.last_synced_at,
               c.last_sync_status,
               c.last_sync_source,
               c.last_sync_error,
               count(p.id) FILTER (WHERE p.is_active) AS active_places
           FROM cities c
           LEFT JOIN places p ON p.city_id = c.id
           WHERE c.is_active
           GROUP BY c.id
           ORDER BY c.sync_count ASC, c.last_synced_at ASC NULLS FIRST, c.tier ASC, c.id ASC
           LIMIT 30"#,
    )
    .fetch_all(&s.pool)
    .await?;

    let recent: Vec<SyncQueueCity> = sqlx::query_as(
        r#"SELECT
               c.id,
               c.name,
               c.slug,
               c.tier,
               c.sync_count,
               c.last_synced_at,
               c.last_sync_status,
               c.last_sync_source,
               c.last_sync_error,
               count(p.id) FILTER (WHERE p.is_active) AS active_places
           FROM cities c
           LEFT JOIN places p ON p.city_id = c.id
           WHERE c.is_active AND c.last_synced_at IS NOT NULL
           GROUP BY c.id
           ORDER BY c.last_synced_at DESC
           LIMIT 20"#,
    )
    .fetch_all(&s.pool)
    .await?;

    Ok(Json(json!({
        "auto_sync_enabled": s.config.auto_sync_enabled,
        "interval_seconds": 300,
        "summary": {
            "total_cities": summary.total_cities,
            "synced_cities": summary.synced_cities,
            "never_synced_cities": summary.never_synced_cities,
            "failed_cities": summary.failed_cities,
            "min_sync_count": summary.min_sync_count,
            "max_sync_count": summary.max_sync_count,
        },
        "next_queue": queue,
        "recent_synced": recent,
    })))
}

#[cfg(test)]
mod tests {
    use super::{
        classify_wikidata_instance, classify_wikipedia_landmark, extract_medical_flags,
        is_overpass_error_remark, make_external_slug, make_slug, merge_candidates,
        nominatim_result_to_candidate, parse_wikipedia_target, parse_wkt_point,
        photon_feature_to_candidate, upgrade_wikimedia_https, wikidata_binding_to_candidate,
        NominatimResult, PhotonFeature, PhotonGeometry, PhotonProperties, SyncCandidate,
        WikidataBinding,
    };
    use std::collections::HashMap;

    #[test]
    fn photon_fallback_filters_distant_results() {
        let near = PhotonFeature {
            geometry: PhotonGeometry {
                coordinates: vec![112.2373, -7.5501],
            },
            properties: PhotonProperties {
                osm_type: Some("W".into()),
                osm_id: Some(304620874),
                osm_key: Some("amenity".into()),
                osm_value: Some("hospital".into()),
                name: Some("RSUD Jombang".into()),
                street: None,
                housenumber: None,
            },
        };
        assert!(photon_feature_to_candidate(near, -7.552979, 112.248522).is_some());

        let far = PhotonFeature {
            geometry: PhotonGeometry {
                coordinates: vec![115.1694, -8.7377],
            },
            properties: PhotonProperties {
                osm_type: Some("N".into()),
                osm_id: Some(7041294989),
                osm_key: Some("amenity".into()),
                osm_value: Some("restaurant".into()),
                name: Some("Putra Jombang".into()),
                street: None,
                housenumber: None,
            },
        };
        assert!(photon_feature_to_candidate(far, -7.552979, 112.248522).is_none());
    }

    #[test]
    fn parses_wikidata_binding_and_upgrades_commons_image() {
        let mut row = HashMap::new();
        row.insert(
            "item".into(),
            WikidataBinding {
                value: "http://www.wikidata.org/entity/Q134881671".into(),
            },
        );
        row.insert(
            "instance".into(),
            WikidataBinding {
                value: "http://www.wikidata.org/entity/Q4989906".into(),
            },
        );
        row.insert(
            "itemLabel".into(),
            WikidataBinding {
                value: "Monumen Ringin Contong".into(),
            },
        );
        row.insert(
            "itemDescription".into(),
            WikidataBinding {
                value: "Monumen bersejarah di Jombang".into(),
            },
        );
        row.insert(
            "coord".into(),
            WikidataBinding {
                value: "Point(112.237972 -7.538437)".into(),
            },
        );
        row.insert(
            "image".into(),
            WikidataBinding {
                value: "http://commons.wikimedia.org/wiki/Special:FilePath/Ringin.jpg".into(),
            },
        );

        let c = wikidata_binding_to_candidate(&row).expect("valid wikidata binding");
        assert_eq!(c.category_slug, "wisata");
        assert_eq!(c.db_source, "partner");
        assert!(c.osm_id.is_none());
        assert_eq!(
            c.image_url.as_deref(),
            Some("https://commons.wikimedia.org/wiki/Special:FilePath/Ringin.jpg")
        );
        assert_eq!(
            parse_wkt_point("Point(112.237972 -7.538437)"),
            Some((-7.538437, 112.237972))
        );
        assert_eq!(classify_wikidata_instance("Q16917"), Some("rumah-sakit"));
        assert!(upgrade_wikimedia_https("http://evil.example/img.jpg").is_none());
    }

    #[test]
    fn parses_nominatim_and_merges_duplicate_by_name_and_distance() {
        let nom = NominatimResult {
            osm_type: Some("way".into()),
            osm_id: Some(304620874),
            lat: Some("-7.5500944".into()),
            lon: Some("112.2373322".into()),
            category: Some("amenity".into()),
            place_type: Some("hospital".into()),
            name: Some("RSUD Jombang".into()),
            display_name: Some("RSUD Jombang, Jalan Empu Tantular, Jombang, Indonesia".into()),
        };
        let c1 = nominatim_result_to_candidate(nom, -7.552979, 112.248522).unwrap();
        assert_eq!(c1.category_slug, "rumah-sakit");
        assert!(c1.has_emergency);
        assert_eq!(
            c1.address.as_deref(),
            Some("Jalan Empu Tantular, Jombang, Indonesia")
        );

        let c2 = SyncCandidate {
            osm_type: None,
            osm_id: None,
            category_slug: "rumah-sakit",
            name: "RSUD Jombang".into(),
            slug: make_external_slug("RSUD Jombang", "wd", "Q99"),
            address: None,
            latitude: -7.5502,
            longitude: 112.2374,
            phone: Some("0321-863502".into()),
            website_url: Some("https://rsudjombang.go.id".into()),
            opening_hours: None,
            is_24_hours: true,
            has_emergency: true,
            description: Some("Rumah sakit rujukan".into()),
            image_url: None,
            db_source: "partner",
            wiki_target: None,
        };

        let mut merged = vec![c1];
        merge_candidates(vec![c2], &mut merged);
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].phone.as_deref(), Some("0321-863502"));
        assert_eq!(
            merged[0].website_url.as_deref(),
            Some("https://rsudjombang.go.id")
        );
    }

    #[test]
    fn filters_wikipedia_geosearch_to_landmarks_and_facilities() {
        assert_eq!(classify_wikipedia_landmark("Candi Rimbi"), Some("wisata"));
        assert_eq!(
            classify_wikipedia_landmark("Stasiun Peterongan"),
            Some("transportasi")
        );
        assert_eq!(
            classify_wikipedia_landmark("RSUD Dr. Soetomo"),
            Some("rumah-sakit")
        );
        assert_eq!(classify_wikipedia_landmark("Kabupaten Aceh Jaya"), None);
    }

    #[test]
    fn slug_separates_osm_types_with_same_id() {
        assert_ne!(
            make_slug("Alun-alun", "node", 100),
            make_slug("Alun-alun", "way", 100)
        );
    }

    #[test]
    fn parses_wikipedia_language_prefix() {
        assert_eq!(
            parse_wikipedia_target(Some("en:Borobudur"), "Candi Borobudur"),
            ("en", "Borobudur")
        );
        assert_eq!(
            parse_wikipedia_target(Some("id:Gedung Sate"), "Gedung Sate"),
            ("id", "Gedung Sate")
        );
        assert_eq!(
            parse_wikipedia_target(None, "Taman Mini"),
            ("id", "Taman Mini")
        );
    }

    #[test]
    fn detects_overpass_runtime_error_remarks() {
        assert!(is_overpass_error_remark(Some(
            "runtime error: Query timed out in \"recurse\""
        )));
        assert!(!is_overpass_error_remark(Some("some benign notice")));
        assert!(!is_overpass_error_remark(None));
    }

    #[test]
    fn medical_flags_do_not_mark_pharmacies_as_24h_er() {
        let mut pharmacy = HashMap::new();
        pharmacy.insert("amenity".into(), "pharmacy".into());
        assert_eq!(
            extract_medical_flags(&pharmacy, "rumah-sakit", None),
            (false, false)
        );

        let mut hospital = HashMap::new();
        hospital.insert("amenity".into(), "hospital".into());
        assert_eq!(
            extract_medical_flags(&hospital, "rumah-sakit", None),
            (true, true)
        );
    }
}
