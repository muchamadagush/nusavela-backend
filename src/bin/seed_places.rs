use clap::{Parser, ValueEnum};
use nusavela_backend::models::{https_url, validate_coordinates};
use serde::Serialize;
use serde_json::Value;
use std::path::PathBuf;

#[derive(Clone, Copy, ValueEnum)]
enum SourcePreset {
    Kemenkes,
    Overture,
    Foursquare,
    Partner,
}

impl SourcePreset {
    fn db_source(self) -> &'static str {
        match self {
            Self::Kemenkes => "admin",
            Self::Overture | Self::Foursquare | Self::Partner => "partner",
        }
    }

    fn tag(self) -> &'static str {
        match self {
            Self::Kemenkes => "kemenkes",
            Self::Overture => "overture",
            Self::Foursquare => "foursquare",
            Self::Partner => "partner",
        }
    }

    fn default_category(self) -> Option<&'static str> {
        match self {
            Self::Kemenkes => Some("rumah-sakit"),
            _ => None,
        }
    }

    fn default_verified(self) -> bool {
        matches!(self, Self::Kemenkes)
    }
}

#[derive(Parser)]
#[command(
    about = "Import multi-source POIs & Kemenkes hospitals (JSON array or GeoJSON FeatureCollection)"
)]
struct Args {
    #[arg(long)]
    file: PathBuf,
    #[arg(long, value_enum, default_value_t = SourcePreset::Partner)]
    preset: SourcePreset,
    #[arg(long, default_value_t = 500)]
    batch_size: usize,
    #[arg(long, default_value_t = 50000.)]
    max_city_distance: f64,
    #[arg(long)]
    check_only: bool,
}

#[derive(Debug, Serialize)]
struct NormalizedPlace {
    category_slug: String,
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
    is_verified: bool,
}

fn fnv1a_hex(parts: &[&str]) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in parts {
        for &b in part.as_bytes() {
            hash ^= u64::from(b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    format!("{hash:016x}")
}

fn make_deterministic_slug(preset_tag: &str, name: &str, lat: f64, lng: f64) -> String {
    let base = deunicode::deunicode(name)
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
    let coord_key = format!("{lat:.5},{lng:.5}");
    let digest = fnv1a_hex(&[preset_tag, name, &coord_key]);
    let short_hash = &digest[..8];
    if trimmed.is_empty() {
        format!("{preset_tag}-{short_hash}")
    } else {
        format!("{trimmed}-{short_hash}")
    }
}

fn normalize_category(raw: &str) -> Option<&'static str> {
    let v = raw.trim().to_ascii_lowercase();
    if [
        "rumah-sakit",
        "hospital",
        "clinic",
        "pharmacy",
        "health",
        "medical",
        "faskes",
        "rs",
        "puskesmas",
    ]
    .iter()
    .any(|k| v == *k || v.contains(k))
    {
        Some("rumah-sakit")
    } else if [
        "wisata",
        "tourism",
        "attraction",
        "tourist_attraction",
        "landmark",
        "museum",
        "beach",
        "park",
        "waterfall",
        "historic",
        "monument",
        "zoo",
        "gallery",
    ]
    .iter()
    .any(|k| v == *k || v.contains(k))
    {
        Some("wisata")
    } else if [
        "kuliner",
        "restaurant",
        "cafe",
        "coffee",
        "bakery",
        "food",
        "culinary",
        "eat_and_drink",
        "umkm",
    ]
    .iter()
    .any(|k| v == *k || v.contains(k))
    {
        Some("kuliner")
    } else if [
        "transportasi",
        "transport",
        "transit",
        "station",
        "airport",
        "aerodrome",
        "ferry",
        "port",
        "terminal",
        "bus_station",
    ]
    .iter()
    .any(|k| v == *k || v.contains(k))
    {
        Some("transportasi")
    } else if [
        "layanan-publik",
        "public_service",
        "government",
        "police",
        "fire_station",
        "post_office",
        "townhall",
        "civic",
    ]
    .iter()
    .any(|k| v == *k || v.contains(k))
    {
        Some("layanan-publik")
    } else {
        None
    }
}

fn first_str<'a>(obj: &'a serde_json::Map<String, Value>, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| obj.get(*k).and_then(Value::as_str).map(str::trim))
        .filter(|s| !s.is_empty())
}

fn first_f64(obj: &serde_json::Map<String, Value>, keys: &[&str]) -> Option<f64> {
    for k in keys {
        if let Some(v) = obj.get(*k) {
            if let Some(n) = v.as_f64() {
                return Some(n);
            }
            if let Some(s) = v.as_str() {
                if let Ok(n) = s.trim().parse::<f64>() {
                    return Some(n);
                }
            }
        }
    }
    None
}

fn normalize_record(
    obj: &serde_json::Map<String, Value>,
    coords_override: Option<(f64, f64)>,
    preset: SourcePreset,
) -> Option<NormalizedPlace> {
    let name = first_str(obj, &["name", "nama", "nama_rs", "title"])
        .or_else(|| obj.get("names")?.get("primary")?.as_str().map(str::trim))
        .filter(|s| s.chars().count() >= 2 && s.chars().count() <= 255)?
        .to_owned();

    let (lat, lng) = match coords_override {
        Some((la, lo)) => (la, lo),
        None => (
            first_f64(obj, &["latitude", "lat", "lintang"])?,
            first_f64(obj, &["longitude", "lng", "lon", "bujur"])?,
        ),
    };
    validate_coordinates(lat, lng).ok()?;

    let raw_cat = first_str(
        obj,
        &["category_slug", "category", "kategori", "type", "jenis"],
    )
    .or_else(|| {
        obj.get("categories")?
            .get("primary")?
            .as_str()
            .map(str::trim)
    });
    let category_slug = raw_cat
        .and_then(normalize_category)
        .or_else(|| preset.default_category())?
        .to_owned();

    let address = first_str(obj, &["address", "alamat"])
        .map(str::to_owned)
        .or_else(|| {
            obj.get("addresses")?
                .get(0)?
                .get("freeform")?
                .as_str()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
        });
    let phone = first_str(obj, &["phone", "telepon", "no_telp"])
        .or_else(|| obj.get("phones")?.get(0)?.as_str().map(str::trim))
        .map(|s| s.chars().take(50).collect());
    let website_url = first_str(obj, &["website_url", "website", "url"])
        .or_else(|| obj.get("websites")?.get(0)?.as_str().map(str::trim))
        .and_then(https_url);
    let image_url = first_str(obj, &["image_url", "image", "photo"]).and_then(https_url);
    let description = first_str(obj, &["description", "deskripsi", "kelas_rs"]).map(str::to_owned);
    let opening_hours = first_str(obj, &["opening_hours", "jam_operasional"])
        .map(|s| s.chars().take(255).collect::<String>());

    let is_kemenkes = matches!(preset, SourcePreset::Kemenkes);
    let is_24_hours = obj
        .get("is_24_hours")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| {
            is_kemenkes
                || opening_hours
                    .as_deref()
                    .is_some_and(|h| h.eq_ignore_ascii_case("24/7"))
        });
    let has_emergency = obj
        .get("has_emergency")
        .and_then(Value::as_bool)
        .unwrap_or(is_kemenkes);
    let is_verified = obj
        .get("is_verified")
        .and_then(Value::as_bool)
        .unwrap_or_else(|| preset.default_verified());

    let slug = make_deterministic_slug(preset.tag(), &name, lat, lng);

    Some(NormalizedPlace {
        category_slug,
        name,
        slug,
        address,
        latitude: lat,
        longitude: lng,
        phone,
        website_url,
        opening_hours,
        is_24_hours,
        has_emergency,
        description,
        image_url,
        is_verified,
    })
}

fn parse_places_json(
    raw: &[u8],
    preset: SourcePreset,
) -> anyhow::Result<(Vec<NormalizedPlace>, usize)> {
    let root: Value = serde_json::from_slice(raw)?;
    let mut parsed = Vec::new();
    let mut skipped = 0_usize;

    if root.get("type").and_then(Value::as_str) == Some("FeatureCollection") {
        let features = root
            .get("features")
            .and_then(Value::as_array)
            .ok_or_else(|| anyhow::anyhow!("GeoJSON FeatureCollection missing features array"))?;
        for f in features {
            let Some(props) = f.get("properties").and_then(Value::as_object) else {
                skipped += 1;
                continue;
            };
            let coords = f
                .get("geometry")
                .and_then(|g| g.get("coordinates"))
                .and_then(Value::as_array)
                .and_then(|arr| {
                    let lng = arr.first()?.as_f64()?;
                    let lat = arr.get(1)?.as_f64()?;
                    Some((lat, lng))
                });
            match normalize_record(props, coords, preset) {
                Some(place) => parsed.push(place),
                None => skipped += 1,
            }
        }
        return Ok((parsed, skipped));
    }

    let items = if let Some(arr) = root.as_array() {
        arr
    } else if let Some(arr) = root.get("data").and_then(Value::as_array) {
        arr
    } else if let Some(arr) = root.get("places").and_then(Value::as_array) {
        arr
    } else {
        anyhow::bail!(
            "Expected GeoJSON FeatureCollection, JSON array, or object with data/places array"
        );
    };

    for item in items {
        let Some(obj) = item.as_object() else {
            skipped += 1;
            continue;
        };
        match normalize_record(obj, None, preset) {
            Some(place) => parsed.push(place),
            None => skipped += 1,
        }
    }
    Ok((parsed, skipped))
}

const UPSERT_BATCH_SQL: &str = r#"
WITH input AS (
    SELECT * FROM jsonb_to_recordset($1) AS x(
        category_slug text,
        name text,
        slug text,
        address text,
        latitude float8,
        longitude float8,
        phone text,
        website_url text,
        opening_hours text,
        is_24_hours bool,
        has_emergency bool,
        description text,
        image_url text,
        is_verified bool
    )
), assigned AS (
    SELECT i.*, c.id AS city_id, c.assignment
    FROM input i
    CROSS JOIN LATERAL (
        SELECT id, assignment FROM (
            SELECT id, 'boundary' AS assignment, 0 AS priority,
                   ST_Distance(geom, ST_SetSRID(ST_MakePoint(i.longitude, i.latitude), 4326)::geography) AS distance
            FROM cities
            WHERE is_active AND boundary IS NOT NULL
              AND ST_Covers(boundary, ST_SetSRID(ST_MakePoint(i.longitude, i.latitude), 4326))
            UNION ALL
            SELECT id, 'nearest_centroid' AS assignment, 1 AS priority,
                   ST_Distance(geom, ST_SetSRID(ST_MakePoint(i.longitude, i.latitude), 4326)::geography) AS distance
            FROM cities
            WHERE is_active
              AND ST_DWithin(geom, ST_SetSRID(ST_MakePoint(i.longitude, i.latitude), 4326)::geography, $2)
        ) choices
        ORDER BY priority, distance, id
        LIMIT 1
    ) c
)
INSERT INTO places(
    city_id, category_id, name, slug, address, latitude, longitude,
    phone, website_url, opening_hours, is_24_hours, has_emergency,
    description, image_url, is_verified, source, city_assignment, is_active, last_verified_at
)
SELECT
    a.city_id, cat.id, left(a.name, 255), left(a.slug, 300), a.address,
    a.latitude, a.longitude, left(a.phone, 50), a.website_url, left(a.opening_hours, 255),
    a.is_24_hours, a.has_emergency, a.description, a.image_url,
    a.is_verified, $3, a.assignment, true, now()
FROM assigned a
JOIN categories cat ON cat.slug = a.category_slug
ON CONFLICT (city_id, slug) DO UPDATE SET
    name = EXCLUDED.name,
    address = COALESCE(EXCLUDED.address, places.address),
    phone = COALESCE(EXCLUDED.phone, places.phone),
    website_url = COALESCE(EXCLUDED.website_url, places.website_url),
    opening_hours = COALESCE(EXCLUDED.opening_hours, places.opening_hours),
    is_24_hours = EXCLUDED.is_24_hours OR places.is_24_hours,
    has_emergency = EXCLUDED.has_emergency OR places.has_emergency,
    description = COALESCE(EXCLUDED.description, places.description),
    image_url = COALESCE(EXCLUDED.image_url, places.image_url),
    is_verified = places.is_verified OR EXCLUDED.is_verified,
    last_verified_at = now(),
    updated_at = now()
WHERE places.source = EXCLUDED.source OR places.source = 'osm'
"#;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    dotenvy::dotenv().ok();
    let a = Args::parse();
    anyhow::ensure!(
        (1..=5000).contains(&a.batch_size)
            && a.max_city_distance.is_finite()
            && (100.0..=200000.).contains(&a.max_city_distance),
        "Invalid batch size or max city distance"
    );

    let raw = tokio::fs::read(&a.file).await?;
    let (places, skipped) = parse_places_json(&raw, a.preset)?;

    if a.check_only {
        println!(
            "{}",
            serde_json::json!({
                "status": "valid",
                "preset": a.preset.tag(),
                "db_source": a.preset.db_source(),
                "parsed": places.len(),
                "skipped": skipped,
                "imported": false
            })
        );
        return Ok(());
    }

    let pool = sqlx::postgres::PgPoolOptions::new()
        .max_connections(3)
        .connect(&std::env::var("DATABASE_URL")?)
        .await?;
    sqlx::migrate!().run(&pool).await?;

    let active_cities: i64 = sqlx::query_scalar("SELECT count(*) FROM cities WHERE is_active")
        .fetch_one(&pool)
        .await?;
    anyhow::ensure!(
        active_cities > 0,
        "Import cities before running seed_places"
    );

    let mut upserted = 0_u64;
    for chunk in places.chunks(a.batch_size) {
        let done = sqlx::query(UPSERT_BATCH_SQL)
            .bind(serde_json::to_value(chunk)?)
            .bind(a.max_city_distance)
            .bind(a.preset.db_source())
            .execute(&pool)
            .await?;
        upserted += done.rows_affected();
    }

    println!(
        "{}",
        serde_json::json!({
            "status": "imported",
            "preset": a.preset.tag(),
            "parsed": places.len(),
            "skipped": skipped,
            "upserted": upserted
        })
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{normalize_category, parse_places_json, SourcePreset};

    #[test]
    fn parses_overture_geojson_and_kemenkes_hospital_json() {
        let overture_geojson = br#"{
          "type": "FeatureCollection",
          "features": [
            {
              "type": "Feature",
              "geometry": { "type": "Point", "coordinates": [107.6098, -6.9178] },
              "properties": {
                "names": { "primary": "Kopi Braga" },
                "categories": { "primary": "cafe" },
                "addresses": [{ "freeform": "Jl. Braga No.10, Bandung" }],
                "websites": ["https://kopibraga.example.com"]
              }
            }
          ]
        }"#;
        let (places, skipped) =
            parse_places_json(overture_geojson, SourcePreset::Overture).unwrap();
        assert_eq!(skipped, 0);
        assert_eq!(places.len(), 1);
        assert_eq!(places[0].category_slug, "kuliner");
        assert_eq!(places[0].name, "Kopi Braga");
        assert!(!places[0].is_verified);

        let kemenkes_json = br#"[
          {
            "nama_rs": "RSUD Dr. Soetomo",
            "alamat": "Jl. Mayjen Prof. Dr. Moestopo No.6-8",
            "lintang": -7.26815,
            "bujur": 112.75824,
            "telepon": "031-5501078"
          }
        ]"#;
        let (hospitals, h_skipped) =
            parse_places_json(kemenkes_json, SourcePreset::Kemenkes).unwrap();
        assert_eq!(h_skipped, 0);
        assert_eq!(hospitals.len(), 1);
        assert_eq!(hospitals[0].category_slug, "rumah-sakit");
        assert!(hospitals[0].is_24_hours);
        assert!(hospitals[0].has_emergency);
        assert!(hospitals[0].is_verified);
    }

    #[test]
    fn normalizes_category_aliases_cleanly() {
        assert_eq!(normalize_category("eat_and_drink"), Some("kuliner"));
        assert_eq!(normalize_category("tourist_attraction"), Some("wisata"));
        assert_eq!(normalize_category("bus_station"), Some("transportasi"));
        assert_eq!(normalize_category("government"), Some("layanan-publik"));
        assert_eq!(normalize_category("unknown_xyz"), None);
    }
}
