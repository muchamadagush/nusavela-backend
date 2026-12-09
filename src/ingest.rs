use std::collections::HashMap;

pub fn classify(tags: &HashMap<String, String>) -> Option<&'static str> {
    let tag = |k: &str| tags.get(k).map(String::as_str).unwrap_or("");
    if ["hospital", "clinic", "pharmacy", "doctors", "dentist"].contains(&tag("amenity")) {
        Some("rumah-sakit")
    } else if [
        "attraction",
        "museum",
        "viewpoint",
        "theme_park",
        "zoo",
        "gallery",
    ]
    .contains(&tag("tourism"))
        || [
            "monument",
            "memorial",
            "castle",
            "archaeological_site",
            "ruins",
        ]
        .contains(&tag("historic"))
        || ["beach", "waterfall", "peak", "hot_spring", "cave_entrance"].contains(&tag("natural"))
    {
        Some("wisata")
    } else if ["restaurant", "cafe", "fast_food", "food_court"].contains(&tag("amenity")) {
        Some("kuliner")
    } else if ["station", "halt"].contains(&tag("railway"))
        || ["bus_station", "ferry_terminal"].contains(&tag("amenity"))
        || tag("public_transport") == "station"
        || tag("aeroway") == "aerodrome"
    {
        Some("transportasi")
    } else if ["police", "fire_station", "townhall", "post_office"].contains(&tag("amenity")) {
        Some("layanan-publik")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::classify;
    use std::collections::HashMap;

    #[test]
    fn classifies_tourism_historic_natural_and_ferry_tags() {
        let mut historic = HashMap::new();
        historic.insert("historic".into(), "monument".into());
        assert_eq!(classify(&historic), Some("wisata"));

        let mut natural = HashMap::new();
        natural.insert("natural".into(), "beach".into());
        assert_eq!(classify(&natural), Some("wisata"));

        let mut ferry = HashMap::new();
        ferry.insert("amenity".into(), "ferry_terminal".into());
        assert_eq!(classify(&ferry), Some("transportasi"));
    }
}
