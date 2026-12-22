// Copyright 2026 Seungjin Kim
//
// Licensed under the Apache License, Version 2.0 <LICENSE-APACHE or
// http://www.apache.org/licenses/LICENSE-2.0> or the MIT license
// <LICENSE-MIT or http://opensource.org/licenses/MIT>, at your
// option. This file may not be copied, modified, or distributed
// except according to those terms.

mod wasi_http;

use anyhow::Result;
use rand::seq::IndexedRandom;
use serde_json::{Value, json};
use std::env;
use wasi_http::http_request;
use wasip3::http::types::Method;

wit_bindgen::generate!({ world: "mstd-random-restaurant", path: "wit", generate_all });

#[derive(Debug, Default)]
struct Place {
    name: String,
    lat: f64,
    lng: f64,
    place_id: String,
    address: String,
    rating: f64,
    photo_references: Vec<String>,
    pics_data: Vec<Vec<u8>>,
    pics_alt_texts: Vec<String>,
    mstd_media_ids: Vec<String>,
}

#[derive(thiserror::Error, Debug)]
pub enum MyError {
    #[error("place-random error: {0}")]
    PlaceRandomError(String),
    #[error("No image from google")]
    NoImageFromGoogle,
    #[error("IoError")]
    IoError(#[from] std::io::Error),
    #[error("Anyhow error")]
    AnyhowError(#[from] anyhow::Error),
}

/// Retry a fallible async operation against Mastodon with an increasing
/// backoff between attempts. The wait schedule (seconds between retries)
/// is read from `MSTDN_RETRY_BACKOFF_SECS` (comma-separated) and defaults
/// to 1, 2, 4 and 8 minutes.
async fn retry_with_backoff<F, Fut, T>(
    label: &str,
    mut op: F,
) -> Result<T, MyError>
where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = Result<T>>,
{
    let backoff_secs: Vec<u64> = env::var("MSTDN_RETRY_BACKOFF_SECS")
        .ok()
        .map(|v| {
            v.split(',')
                .filter_map(|s| s.trim().parse::<u64>().ok())
                .collect()
        })
        .filter(|v: &Vec<u64>| !v.is_empty())
        .unwrap_or_else(|| vec![60, 120, 240, 480]);

    for (attempt, secs) in backoff_secs.iter().enumerate() {
        match op().await {
            Ok(v) => return Ok(v),
            Err(e) => {
                eprintln!(
                    "{}: attempt {} failed: {:?}. Retrying in {}s...",
                    label,
                    attempt + 1,
                    e,
                    secs
                );
                sleep(std::time::Duration::from_secs(*secs)).await;
            }
        }
    }

    // Final attempt after the last backoff wait.
    op().await.map_err(|e| {
        MyError::AnyhowError(anyhow::anyhow!(
            "{} failed after {} attempts: {:?}",
            label,
            backoff_secs.len() + 1,
            e
        ))
    })
}

async fn sleep(d: std::time::Duration) {
    wasip3::clocks::monotonic_clock::wait_for(d.as_nanos() as u64).await;
}

const DEFAULT_WEIGHTED_COUNTRIES: &str = concat!(
    r#"{"DE":2,"GB":2,"FR":2,"ES":2,"IT":2,"TW":2,"TH":2,"VN":2,"MX":2,"#,
    r#""PT":2,"KR":2,"CN":0,"RU":0}"#
);

fn country_weights_json_from(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return "{}".to_string();
    }
    if trimmed.starts_with('{')
        || serde_json::from_str::<Value>(trimmed).is_ok()
    {
        return trimmed.to_string();
    }

    // Backward-compatible list of ISO2 codes, each treated as 2x.
    let weights: serde_json::Map<String, Value> = trimmed
        .split(',')
        .map(str::trim)
        .filter(|code| !code.is_empty())
        .map(|code| (code.to_ascii_uppercase(), json!(2.0)))
        .collect();
    Value::Object(weights).to_string()
}

fn country_weights_json() -> String {
    let raw = env::var("WEIGHTED_COUNTRIES")
        .unwrap_or_else(|_| DEFAULT_WEIGHTED_COUNTRIES.to_string());
    country_weights_json_from(&raw)
}

async fn get_random_city(r: &mut Place) -> Result<(), MyError> {
    let weights = country_weights_json();
    let picked =
        lachuoi::place_random::place::get_random_place_with_weights(weights)
            .await
            .map_err(|e| MyError::PlaceRandomError(format!("{e:?}")))?;
    r.lat = picked.latitude;
    r.lng = picked.longitude;

    Ok(())
}

async fn ask_to_google(r: &Place) -> Result<Vec<Value>> {
    let api_key = env::var("GOOGLE_API_KEY").expect("GOOGLE_API_KEY not set");
    let excluded_types_env =
        env::var("EXCLUDED_PLACE_TYPE").unwrap_or_else(|_| {
            "hotel,lodge,lodging,gas_station,convenience_store,\
             grocery_or_supermarket,night_club,bar,cafe"
                .to_string()
        });
    let excluded_types: Vec<&str> =
        excluded_types_env.split(',').map(str::trim).collect();
    let excluded_tags_env = env::var("EXCLUDED_PLACE_TAG_KEYWORDS")
        .unwrap_or_else(|_| "theater,cinema,film".to_string());
    let excluded_tags: Vec<&str> =
        excluded_tags_env.split(',').map(str::trim).collect();

    let url = format!(
        "https://maps.googleapis.com/maps/api/place/nearbysearch/json?location={},{}&radius=50000&type=restaurant&key={}",
        r.lat, r.lng, api_key
    );

    let resp_body = http_request(Method::Get, &url, vec![], None).await?;
    let resp: Value = serde_json::from_slice(&resp_body)?;

    // The Places API returns HTTP 200 even for request errors, so the
    // status field must be checked explicitly.
    match resp["status"].as_str().unwrap_or("") {
        "OK" | "ZERO_RESULTS" | "" => {}
        other => {
            return Err(anyhow::anyhow!(
                "Google Places API error: {} ({})",
                other,
                resp["error_message"].as_str().unwrap_or("no message")
            ));
        }
    }

    let min_rating: f64 = env::var("MIN_RATING")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3.0);
    let min_ratings_total: f64 = env::var("MIN_RATINGS_TOTAL")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(10.0);

    let mut filtered_places: Vec<Value> = Vec::new();
    if let Some(results) = resp["results"].as_array() {
        let debug = env::var("DEBUG_PLACES").is_ok();
        for i in results {
            let name = i["name"].as_str().unwrap_or("?");
            let types =
                i["types"].as_array().map(|v| v.as_slice()).unwrap_or(&[]);
            if types
                .iter()
                .any(|t| excluded_types.contains(&t.as_str().unwrap_or("")))
            {
                if debug {
                    eprintln!(
                        "places-filter: drop '{}' (excluded type in {:?})",
                        name,
                        types
                            .iter()
                            .filter_map(|t| t.as_str())
                            .collect::<Vec<_>>()
                            .join(",")
                    );
                }
                continue;
            }
            if has_excluded_tag(i, &excluded_tags) {
                if debug {
                    eprintln!("places-filter: drop '{}' (excluded tag)", name);
                }
                continue;
            }
            let rating = i["rating"].as_f64().unwrap_or(0_f64);
            let ratings_total =
                i["user_ratings_total"].as_f64().unwrap_or(0_f64);
            if rating >= min_rating && ratings_total >= min_ratings_total {
                filtered_places.push(i.clone());
            } else if debug {
                eprintln!(
                    "places-filter: drop '{}' (rating {} < {} or {} ratings < {})",
                    name, rating, min_rating, ratings_total, min_ratings_total
                );
            }
        }
    }

    Ok(filtered_places)
}

/// Reject a place when any of its Google Places tags contains an excluded
/// keyword (e.g. "movie_theater" or "theater").
fn has_excluded_tag(place: &Value, excluded_keywords: &[&str]) -> bool {
    let Some(tags) = place["types"].as_array() else {
        return false;
    };

    tags.iter().any(|tag| {
        let tag = tag.as_str().unwrap_or("").to_ascii_lowercase();
        excluded_keywords
            .iter()
            .any(|keyword| tag.contains(&keyword.to_ascii_lowercase()))
    })
}

async fn search_nearby(r: &mut Place) -> Result<()> {
    const MAX_CITY_RETRIES: usize = 10;

    let mut filtered_places = ask_to_google(r).await?;
    let mut retries = 0;
    while filtered_places.is_empty() {
        if retries >= MAX_CITY_RETRIES {
            return Err(anyhow::anyhow!(
                "no places found after {} city attempts",
                MAX_CITY_RETRIES
            ));
        }
        retries += 1;
        println!(
            "No places found, trying another city ({}/{})...",
            retries, MAX_CITY_RETRIES
        );
        // 1 second buffer between city retries.
        sleep(std::time::Duration::from_secs(1)).await;
        get_random_city(r).await.map_err(|e| anyhow::anyhow!(e))?;
        filtered_places = ask_to_google(r).await?;
    }

    let p = filtered_places
        .choose(&mut rand::rng())
        .expect("getting filtered_places randomly failed");

    r.place_id = p["place_id"].as_str().unwrap_or_default().to_string();
    r.name = p["name"].as_str().unwrap_or_default().to_string();
    r.rating = p["rating"].as_f64().unwrap_or(0.0);
    r.address = p["vicinity"].as_str().unwrap_or_default().to_string();

    if let Some(photos) = p["photos"].as_array() {
        for photo in photos {
            if let Some(photo_ref) = photo["photo_reference"].as_str() {
                r.photo_references.push(photo_ref.to_string());
            }
        }
    }

    Ok(())
}

// Google Place Details currently returns at most 10 photo references; keep
// this as the ceiling in case that limit grows.
const MAX_PHOTO_REFS: usize = 20;
// Mastodon allows at most 4 media attachments per status.
const MAX_PHOTOS_PER_POST: usize = 4;

async fn get_place_details(r: &mut Place) -> Result<(), MyError> {
    let api_key = env::var("GOOGLE_API_KEY").expect("GOOGLE_API_KEY not set");

    // Always fetch details to get as many photos as possible and the formatted_address.
    let url = format!(
        "https://maps.googleapis.com/maps/api/place/details/json?place_id={}&fields=photos,formatted_address&key={}",
        r.place_id, api_key
    );

    let resp_body = http_request(Method::Get, &url, vec![], None)
        .await
        .map_err(MyError::AnyhowError)?;
    let resp: Value = serde_json::from_slice(&resp_body)
        .map_err(|e| MyError::AnyhowError(e.into()))?;

    if let Some(addr) = resp["result"]["formatted_address"].as_str() {
        r.address = addr.to_string();
    }

    // Clear existing photo references and get all from details
    r.photo_references.clear();
    if let Some(photos) = resp["result"]["photos"].as_array() {
        for photo in photos {
            if let Some(photo_ref) = photo["photo_reference"].as_str() {
                r.photo_references.push(photo_ref.to_string());
            }
        }
    }

    if r.photo_references.is_empty() {
        return Err(MyError::NoImageFromGoogle);
    }

    // Keep at most 20 photo references fetched from Google.
    r.photo_references.truncate(MAX_PHOTO_REFS);

    // Pick 4 photos at random for Mastodon's attachment limit.
    let n = r.photo_references.len().min(MAX_PHOTOS_PER_POST);
    let selected: Vec<String> = r
        .photo_references
        .sample(&mut rand::rng(), n)
        .cloned()
        .collect();
    for (i, photo_ref) in selected.iter().enumerate() {
        let url = format!(
            "https://maps.googleapis.com/maps/api/place/photo?maxwidth=800&photoreference={}&key={}",
            photo_ref, api_key
        );
        let data = http_request(Method::Get, &url, vec![], None)
            .await
            .map_err(MyError::AnyhowError)?;
        println!("Downloaded photo {}/{} ({} bytes)", i + 1, n, data.len());
        r.pics_data.push(data);
    }

    Ok(())
}

async fn generate_alt_texts(r: &mut Place) -> Result<(), MyError> {
    if r.pics_data.is_empty() {
        return Ok(());
    }

    // Alt text is generated by the `image-alt-text` WASI p3 component, which
    // this component imports as `lachuoi:alt-text/alt` and is linked with by
    // `wac` (see the justfile). The provider reads its own key
    // (`SYNTHETIC_API_KEY`, or `GEMINI_API_KEY` for `gemini`) from the env.
    let provider = env::var("ALT_TEXT_PROVIDER")
        .unwrap_or_else(|_| "synthetic".to_string());
    let lang = env::var("ALT_TEXT_LANG").unwrap_or_else(|_| "en".to_string());

    println!(
        "Generating alt-texts for {} images with provider '{}' one by one with 1s buffer...",
        r.pics_data.len(),
        provider
    );

    for (i, data) in r.pics_data.iter().enumerate() {
        if i > 0 {
            // 1 second buffer
            sleep(std::time::Duration::from_secs(1)).await;
        }

        // Google Place Photo always responds with JPEG bytes.
        match lachuoi::alt_text::alt::generate(
            data.clone(),
            "image/jpeg".to_string(),
            provider.clone(),
            lang.clone(),
            "concise".to_string(),
        )
        .await
        {
            Ok(text) => r.pics_alt_texts.push(text),
            Err(e) => {
                println!(
                    "Warning: Failed to generate alt-text for image {}: {:?}",
                    i, e
                );
                r.pics_alt_texts.push("A restaurant image.".to_string());
            }
        }
    }

    // Ensure we have at least one alt-text for each image
    while r.pics_alt_texts.len() < r.pics_data.len() {
        r.pics_alt_texts.push("A restaurant image.".to_string());
    }

    Ok(())
}

async fn upload_mstd_images(r: &mut Place) -> Result<(), MyError> {
    let access_token =
        env::var("MSTDN_ACCESS_TOKEN").expect("MSTDN_ACCESS_TOKEN not set");
    let mstdn_uri = env::var("MSTDN_URI").expect("MSTDN_URI not set");

    for (i, data) in r.pics_data.iter().enumerate() {
        println!(
            "Uploading image {}/{} ({} bytes) to Mastodon...",
            i + 1,
            r.pics_data.len(),
            data.len()
        );
        let alt_text_owned = r
            .pics_alt_texts
            .get(i)
            .cloned()
            .unwrap_or_else(|| "A restaurant image.".to_string());

        let resp_body = retry_with_backoff(
            &format!("upload media {}/{}", i + 1, r.pics_data.len()),
            || async {
                let url = format!("https://{}/api/v2/media", mstdn_uri);
                let boundary = "---------------------------12345678901234567890";
                let alt_text = alt_text_owned.clone();

                let mut body = Vec::new();
                // File part
                body.extend_from_slice(
                    format!("--{}\r\n", boundary).as_bytes(),
                );
                body.extend_from_slice(format!("Content-Disposition: form-data; name=\"file\"; filename=\"img-{}.jpg\"\r\n", i).as_bytes());
                body.extend_from_slice(b"Content-Type: image/jpeg\r\n\r\n");
                body.extend_from_slice(data);
                body.extend_from_slice(b"\r\n");

                // Description part
                body.extend_from_slice(
                    format!("--{}\r\n", boundary).as_bytes(),
                );
                body.extend_from_slice(
                    b"Content-Disposition: form-data; name=\"description\"\r\n\r\n",
                );
                body.extend_from_slice(alt_text.as_bytes());
                body.extend_from_slice(b"\r\n");

                body.extend_from_slice(
                    format!("--{}--\r\n", boundary).as_bytes(),
                );

                let headers = vec![
                    (
                        "Authorization".to_string(),
                        format!("Bearer {}", access_token).into_bytes(),
                    ),
                    (
                        "Content-Type".to_string(),
                        format!("multipart/form-data; boundary={}", boundary)
                            .into_bytes(),
                    ),
                ];

                http_request(Method::Post, &url, headers, Some(body)).await
            },
        )
        .await?;

        let it: Value = serde_json::from_slice(&resp_body)
            .map_err(|e| MyError::AnyhowError(e.into()))?;
        if let Some(id) = it["id"].as_str() {
            r.mstd_media_ids.push(id.to_string());
        }
    }
    Ok(())
}

async fn post_message(r: &Place) -> Result<(), MyError> {
    println!("Posting status message to Mastodon...");

    let msg = format!(
        "{}\n{}\n{}\nhttps://www.google.com/maps/search/?api=1&query={},{}&query_place_id={}\n#food #restaurant",
        r.name,
        r.address,
        rating_stars(r.rating).unwrap_or_default(),
        r.lat,
        r.lng,
        r.place_id,
    );

    retry_with_backoff("post status message", || async {
        let mstdn_uri = env::var("MSTDN_URI").expect("MSTDN_URI not set");
        let access_token =
            env::var("MSTDN_ACCESS_TOKEN").expect("MSTDN_ACCESS_TOKEN not set");

        let b = json!({
            "status": msg,
            "visibility": "public",
            "language": "eng",
            "media_ids": r.mstd_media_ids,
        });

        let body = serde_json::to_vec(&b).map_err(anyhow::Error::from)?;
        let headers = vec![
            (
                "Authorization".to_string(),
                format!("Bearer {}", access_token).into_bytes(),
            ),
            (
                "Content-Type".to_string(),
                "application/json".to_string().into_bytes(),
            ),
        ];

        http_request(
            Method::Post,
            &format!("https://{}/api/v1/statuses", mstdn_uri),
            headers,
            Some(body),
        )
        .await
    })
    .await?;

    println!("New msg posted");
    Ok(())
}

fn rating_stars(rating: f64) -> Option<String> {
    let major = rating.floor() as usize;
    let minor = rating % 1.0;
    let mut star = "★".repeat(major);
    if minor > 0.0 {
        star.push('☆');
    }
    Some(star)
}

async fn run() -> Result<()> {
    for i in 0..10 {
        let mut rr: Place = Place::default();
        if let Err(e) = get_random_city(&mut rr).await {
            eprintln!("Attempt {}: Error picking city: {:?}", i + 1, e);
            continue;
        }

        if let Err(e) = search_nearby(&mut rr).await {
            eprintln!("Attempt {}: Error searching nearby: {:?}", i + 1, e);
            continue;
        }

        println!(
            "Attempt {}: Checking restaurant: {} ({})",
            i + 1,
            rr.name,
            rr.place_id
        );

        match get_place_details(&mut rr).await {
            Ok(_) => {
                if rr.pics_data.len() < 4 {
                    println!(
                        "Only {} images found, trying another...",
                        rr.pics_data.len()
                    );
                    continue;
                }

                println!("Found restaurant with {} images", rr.pics_data.len());
                println!("rating: {}", rr.rating);
                println!("address: {}", rr.address);

                generate_alt_texts(&mut rr).await?;
                upload_mstd_images(&mut rr).await?;
                post_message(&rr).await.map_err(|e| anyhow::anyhow!(e))?;
                return Ok(());
            }
            Err(e) => {
                eprintln!("Attempt {}: Error getting details: {:?}", i + 1, e);
                continue;
            }
        }
    }

    Err(anyhow::anyhow!(
        "Could not find a restaurant with 4 images after 10 attempts"
    ))
}

struct Component;

impl exports::wasi::cli0_3_0::run::Guest for Component {
    async fn run() -> Result<(), ()> {
        if let Err(e) = run().await {
            eprintln!("Error: {:?}", e);
        }
        Ok(())
    }
}

export!(Component);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_country_weights_json_from() {
        let json = r#"{"FR":2,"US":3,"CN":0}"#;
        assert_eq!(country_weights_json_from(json), json);

        let weights: Value =
            serde_json::from_str(&country_weights_json_from("de, GB,,fr"))
                .unwrap();
        assert_eq!(weights, json!({"DE": 2.0, "GB": 2.0, "FR": 2.0}));

        let empty: Value =
            serde_json::from_str(&country_weights_json_from("")).unwrap();
        assert_eq!(empty, json!({}));
    }

    #[test]
    fn test_default_country_weights() {
        let weights: Value =
            serde_json::from_str(DEFAULT_WEIGHTED_COUNTRIES).unwrap();
        for code in [
            "DE", "GB", "FR", "ES", "IT", "TW", "TH", "VN", "MX", "PT", "KR",
        ] {
            assert_eq!(weights[code].as_f64(), Some(2.0), "{code}");
        }
        assert_eq!(weights["CN"].as_f64(), Some(0.0));
        assert_eq!(weights["RU"].as_f64(), Some(0.0));
    }

    #[test]
    fn test_has_excluded_tag_matches_tag() {
        let place = serde_json::json!({
            "types": ["movie_theater", "point_of_interest"],
        });
        let keywords = ["theater", "cinema"];
        assert!(has_excluded_tag(&place, &keywords));
    }

    #[test]
    fn test_has_excluded_tag_allows_restaurant() {
        let place = serde_json::json!({
            "name": "Theater District Bistro",
            "types": ["restaurant", "food"],
        });
        let keywords = ["theater", "cinema"];
        assert!(!has_excluded_tag(&place, &keywords));
    }

    #[test]
    fn test_has_excluded_tag_is_case_insensitive() {
        let place = serde_json::json!({
            "types": ["Movie_Theater"],
        });
        assert!(has_excluded_tag(&place, &["cinema", "THEATER"]));
    }

    #[test]
    fn test_rating_stars() {
        assert_eq!(rating_stars(4.0).unwrap(), "★★★★");
        assert_eq!(rating_stars(4.2).unwrap(), "★★★★☆");
        assert_eq!(rating_stars(3.7).unwrap(), "★★★☆");
    }
}
