use crate::{
    error::{ApiResult, AppError},
    ingest::classify,
    models::https_url,
    routes::catalog::find_city,
    state::AppState,
};
use axum::{
    extract::{Path, State},
    Json,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{collections::HashMap, time::Duration};

const OVERPASS_ENDPOINTS: &[&str] = &[
    "https://overpass-api.de/api/interpreter",
    "https://overpass.private.coffee/api/interpreter",
];
const PHOTON_ENDPOINT: &str = "https://photon.komoot.io/api/";
const OVERPASS_TIMEOUT_SECS: u64 = 12;
const MAX_SYNCED_PLACES: usize = 80;
const MAX_WIKI_LOOKUPS: usize = 4;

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

fn make_slug(value: &str, osm_type: &str, osm_id: i64) -> String {
    let base = deunicode::deunicode(value)
        .to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|v| !v.is_empty())
        .collect::<Vec<_>>()
        .join("-");
    let trimmed = if base.len() > 210 {
        &base[..210]
    } else {
        &base
    };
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
        .header(
            "User-Agent",
            "NusaVela/1.0 (https://nusavela.com; contact@nusavela.com)",
        )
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

fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let d_lat = (lat2 - lat1).to_radians();
    let d_lon = (lon2 - lon1).to_radians();
    let a = (d_lat / 2.0).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (d_lon / 2.0).sin().powi(2);
    6371.0 * 2.0 * a.sqrt().atan2((1.0 - a).sqrt())
}

fn photon_feature_to_overpass_element(
    feature: PhotonFeature,
    city_lat: f64,
    city_lng: f64,
) -> Option<OverpassElement> {
    let lon = *feature.geometry.coordinates.first()?;
    let lat = *feature.geometry.coordinates.get(1)?;
    if !lat.is_finite() || !lon.is_finite() || haversine_km(city_lat, city_lng, lat, lon) > 25.0 {
        return None;
    }
    let osm_type = match feature.properties.osm_type.as_deref()? {
        "N" => "node",
        "W" => "way",
        "R" => "relation",
        _ => return None,
    }
    .to_owned();
    let id = feature.properties.osm_id?;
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

    Some(OverpassElement {
        osm_type,
        id,
        lat: Some(lat),
        lon: Some(lon),
        center: None,
        tags,
    })
}

async fn fetch_photon_fallback_elements(
    client: &reqwest::Client,
    city_short_name: &str,
    city_lat: f64,
    city_lng: f64,
) -> Result<(Vec<OverpassElement>, &'static str), AppError> {
    let tag_queries = [
        ("tourism", city_short_name),
        ("amenity:hospital", city_short_name),
        ("amenity:restaurant", city_short_name),
        ("amenity:bus_station", city_short_name),
        ("railway:station", city_short_name),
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
                .header("User-Agent", "NusaVela/1.0 (https://nusavela.com)")
                .timeout(Duration::from_secs(6))
                .send()
                .await
        });
    }

    let mut seen = std::collections::HashSet::new();
    let mut elements = Vec::new();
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
            if let Some(el) = photon_feature_to_overpass_element(f, city_lat, city_lng) {
                if seen.insert((el.osm_type.clone(), el.id)) {
                    elements.push(el);
                }
            }
        }
    }

    if any_ok {
        Ok((elements, PHOTON_ENDPOINT))
    } else {
        Err(AppError::Unavailable)
    }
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

fn haversine_km(lat1: f64, lon1: f64, lat2: f64, lon2: f64) -> f64 {
    let d_lat = (lat2 - lat1).to_radians();
    let d_lon = (lon2 - lon1).to_radians();
    let a = (d_lat / 2.0).sin().powi(2)
        + lat1.to_radians().cos() * lat2.to_radians().cos() * (d_lon / 2.0).sin().powi(2);
    6371.0 * 2.0 * a.sqrt().atan2((1.0 - a).sqrt())
}

fn photon_feature_to_overpass_element(
    feature: PhotonFeature,
    city_lat: f64,
    city_lng: f64,
) -> Option<OverpassElement> {
    let lon = *feature.geometry.coordinates.first()?;
    let lat = *feature.geometry.coordinates.get(1)?;
    if !lat.is_finite() || !lon.is_finite() || haversine_km(city_lat, city_lng, lat, lon) > 25.0 {
        return None;
    }
    let osm_type = match feature.properties.osm_type.as_deref()? {
        "N" => "node",
        "W" => "way",
        "R" => "relation",
        _ => return None,
    }
    .to_owned();
    let id = feature.properties.osm_id?;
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

    Some(OverpassElement {
        osm_type,
        id,
        lat: Some(lat),
        lon: Some(lon),
        center: None,
        tags,
    })
}

async fn fetch_photon_fallback_elements(
    client: &reqwest::Client,
    city_short_name: &str,
    city_lat: f64,
    city_lng: f64,
) -> Result<(Vec<OverpassElement>, &'static str), AppError> {
    let tag_queries = [
        ("tourism", city_short_name),
        ("amenity:hospital", city_short_name),
        ("amenity:restaurant", city_short_name),
        ("amenity:bus_station", city_short_name),
        ("railway:station", city_short_name),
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
                .header("User-Agent", "NusaVela/1.0 (https://nusavela.com)")
                .timeout(Duration::from_secs(6))
                .send()
                .await
        });
    }

    let mut seen = std::collections::HashSet::new();
    let mut elements = Vec::new();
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
            if let Some(el) = photon_feature_to_overpass_element(f, city_lat, city_lng) {
                if seen.insert((el.osm_type.clone(), el.id)) {
                    elements.push(el);
                }
            }
        }
    }

    if any_ok {
        Ok((elements, PHOTON_ENDPOINT))
    } else {
        Err(AppError::Unavailable)
    }
}

async fn fetch_overpass_elements(
    client: &reqwest::Client,
    query: &str,
    city_short_name: &str,
    city_lat: f64,
    city_lng: f64,
) -> Result<(Vec<OverpassElement>, &'static str), AppError> {
    for &endpoint in OVERPASS_ENDPOINTS {
        let response = client
            .post(endpoint)
            .header("User-Agent", "NusaVela/1.0 (https://nusavela.com)")
            .form(&[("data", query)])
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

        return Ok((parsed.elements, endpoint));
    }

    tracing::warn!("All Overpass endpoints failed; falling back to Photon OSM search");
    fetch_photon_fallback_elements(client, city_short_name, city_lat, city_lng).await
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

pub async fn sync_city_public_api(
    State(s): State<AppState>,
    Path(slug): Path<String>,
) -> ApiResult<Value> {
    let city = find_city(&s.pool, &slug).await?;

    let existing_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM places WHERE city_id = $1 AND is_active")
            .bind(&city.id)
            .fetch_one(&s.pool)
            .await?;

    let overpass_query = build_overpass_query(city.latitude, city.longitude);
    let (elements, endpoint_used) = fetch_overpass_elements(
        &s.client,
        &overpass_query,
        &city.short_name,
        city.latitude,
        city.longitude,
    )
    .await?;
    let upstream_elements = elements.len();

    let cat_rows: Vec<(String, i32)> = sqlx::query_as("SELECT slug, id FROM categories")
        .fetch_all(&s.pool)
        .await?;
    let cat_map: HashMap<String, i32> = cat_rows.into_iter().collect();

    let mut synced = 0_usize;
    let mut wiki_lookups = 0_usize;

    for el in elements {
        let Some(name) = el
            .tags
            .get("name:id")
            .or_else(|| el.tags.get("name"))
            .map(|s| s.trim())
            .filter(|s| s.len() >= 2 && s.len() <= 250)
        else {
            continue;
        };

        let Some(cat_slug) = classify(&el.tags) else {
            continue;
        };
        let Some(&cat_id) = cat_map.get(cat_slug) else {
            continue;
        };

        let (lat, lon) = match (el.lat, el.lon, el.center) {
            (Some(a), Some(b), _) => (a, b),
            (_, _, Some(c)) => (c.lat, c.lon),
            _ => continue,
        };
        if !lat.is_finite()
            || !lon.is_finite()
            || !(-90.0..=90.0).contains(&lat)
            || !(-180.0..=180.0).contains(&lon)
        {
            continue;
        }

        let osm_type = match el.osm_type.as_str() {
            "node" | "way" | "relation" => el.osm_type.clone(),
            _ => continue,
        };

        let place_slug = make_slug(name, &osm_type, el.id);
        let address = extract_address(&el.tags);
        let phone = el
            .tags
            .get("phone")
            .or_else(|| el.tags.get("contact:phone"))
            .map(|s| s.chars().take(50).collect::<String>());
        let opening_hours = el
            .tags
            .get("opening_hours")
            .map(|s| s.chars().take(255).collect::<String>());
        let (is_24_hours, has_emergency) =
            extract_medical_flags(&el.tags, cat_slug, opening_hours.as_deref());

        let (mut image_url, mut description) = (
            el.tags.get("image").and_then(|u| https_url(u)),
            el.tags
                .get("description:id")
                .or_else(|| el.tags.get("description"))
                .cloned(),
        );
        if cat_slug == "wisata"
            && (image_url.is_none() || description.is_none())
            && wiki_lookups < MAX_WIKI_LOOKUPS
            && (el.tags.contains_key("wikipedia") || el.tags.contains_key("wikidata"))
        {
            wiki_lookups += 1;
            let (w_img, w_desc) = fetch_wikipedia_thumb_and_extract(
                &s.client,
                el.tags.get("wikipedia").map(String::as_str),
                name,
            )
            .await;
            if image_url.is_none() {
                image_url = w_img;
            }
            if description.is_none() {
                description = w_desc;
            }
        }

        let res = sqlx::query(
            r#"INSERT INTO places(
                osm_type, osm_id, city_id, category_id, name, slug, address,
                latitude, longitude, phone, opening_hours, is_24_hours, has_emergency,
                description, image_url, is_verified, source, city_assignment, is_active, last_verified_at
            ) VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,true,'osm','nearest_centroid',true,now())
            ON CONFLICT (osm_type, osm_id) DO UPDATE SET
                city_id = EXCLUDED.city_id,
                category_id = EXCLUDED.category_id,
                name = EXCLUDED.name,
                latitude = EXCLUDED.latitude,
                longitude = EXCLUDED.longitude,
                address = COALESCE(EXCLUDED.address, places.address),
                phone = COALESCE(EXCLUDED.phone, places.phone),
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
        .bind(&osm_type)
        .bind(el.id)
        .bind(&city.id)
        .bind(cat_id)
        .bind(name)
        .bind(&place_slug)
        .bind(&address)
        .bind(lat)
        .bind(lon)
        .bind(&phone)
        .bind(&opening_hours)
        .bind(is_24_hours)
        .bind(has_emergency)
        .bind(&description)
        .bind(&image_url)
        .execute(&s.pool)
        .await;

        match res {
            Ok(done) => {
                if done.rows_affected() > 0 {
                    synced += 1;
                }
            }
            Err(err) => {
                tracing::warn!(
                    error = %err,
                    osm_type = %osm_type,
                    osm_id = el.id,
                    city_id = %city.id,
                    "Failed to upsert synced place"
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

    let primary_source = if endpoint_used == PHOTON_ENDPOINT {
        "Photon OSM Search API (ODbL)"
    } else {
        "OpenStreetMap Overpass API (ODbL)"
    };
    let note = (synced == 0).then(|| {
        format!(
            "Upstream endpoint ({endpoint_used}) returned {upstream_elements} elements, 0 new/updated places for coordinates ({:.4}, {:.4})",
            city.latitude, city.longitude
        )
    });

    Ok(Json(json!({
        "city_id": city.id,
        "city_slug": city.slug,
        "city_name": city.name,
        "synced_from_overpass": synced,
        "upstream_elements": upstream_elements,
        "endpoint_used": endpoint_used,
        "previous_places": existing_count,
        "total_active_places": final_count,
        "note": note,
        "sources": [primary_source, "Wikipedia REST API (CC BY-SA)"]
    })))
}

#[cfg(test)]
mod tests {
    use super::{
        extract_medical_flags, is_overpass_error_remark, make_slug, parse_wikipedia_target,
        photon_feature_to_overpass_element, PhotonFeature, PhotonGeometry, PhotonProperties,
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
        assert!(photon_feature_to_overpass_element(near, -7.552979, 112.248522).is_some());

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
        assert!(photon_feature_to_overpass_element(far, -7.552979, 112.248522).is_none());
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
