use anyhow::{Context, Result};
use reqwest::Client;
use scraper::{Html, Selector};

use crate::cli::GlobalOpts;
use crate::commands::{Outcome, exact};
use crate::twitch::retry::{check_http_status, classify_request, with_retry};
use crate::twitch::tracker::with_tracker_cookies;
use crate::util::parse_timestamp;

/// Identify the streamer and VOD ID from a StreamsCharts stream URL.
///
/// TwitchTracker has no per-stream pages, so only StreamsCharts
/// `channels/<user>/streams/<id>` URLs are supported. The ID is the Twitch
/// broadcast ID, verified against live pages.
///
/// `pub(crate)` so interactive prompts can validate URLs too.
///
/// # Arguments
///
/// * `url` - Stream page URL.
///
/// # Returns
///
/// Lowercase username and broadcast ID.
///
/// # Errors
///
/// Returns an error for unparsable URLs, unsupported hosts or paths, and
/// non-numeric IDs.
pub(crate) fn parse_tracker_target(page_url: &str) -> Result<(String, u64)> {
    let parsed = url::Url::parse(page_url).context("Invalid URL")?;
    let host = parsed
        .host_str()
        .unwrap_or_default()
        .trim_start_matches("www.");
    let segments: Vec<&str> = parsed
        .path_segments()
        .map(|parts| parts.filter(|part| !part.is_empty()).collect())
        .unwrap_or_default();

    let (username, id_text) = match (host, segments.as_slice()) {
        ("streamscharts.com", ["channels", username, "streams", id]) => (*username, *id),
        _ => anyhow::bail!("Unsupported tracker URL: expected a StreamsCharts stream page"),
    };
    let id = id_text
        .parse::<u64>()
        .context("Invalid VOD ID in tracker URL")?;
    Ok((username.to_lowercase(), id))
}

/// Recovery instructions when a tracker stream page cannot be read.
///
/// StreamsCharts bot-guards its stream pages against HTTP clients, but
/// browsers pass. The username and broadcast ID already parsed from the URL
/// plus the start time shown on the page are everything `exact` needs, so a
/// blocked (or timestamp-less) page degrades to one manual step.
///
/// # Arguments
///
/// * `username` - Streamer login name parsed from the URL.
/// * `id` - Broadcast ID parsed from the URL.
///
/// # Returns
///
/// Human-readable recovery steps mentioning both values.
///
/// # Examples
///
/// ```
/// use tbf_new::commands::link::tracker_unreachable_hint;
///
/// let hint = tracker_unreachable_hint("spinahalina", 318669276645);
/// assert!(hint.contains("spinahalina"));
/// assert!(hint.contains("318669276645"));
/// assert!(hint.contains("tbf exact"));
/// ```
pub fn tracker_unreachable_hint(username: &str, id: u64) -> String {
    format!(
        "StreamsCharts stream pages are bot-guarded. Open the URL in a browser, \
         note the stream start time, then run: \
         tbf exact {username} {id} \"<start>\" (for example: tbf exact {username} {id} \"2026-09-21 16:21\")"
    )
}
/// Extract timestamps from a tracker URL and run an exact lookup.
///
/// Falls back to manual recovery steps when the page is bot-guarded: the
/// username and broadcast ID are already known from the URL, so only the
/// start time (visible in a browser) is missing.
///
/// # Arguments
///
/// * `client` - Shared HTTP client.
/// * `url` - StreamsCharts stream page URL.
/// * `opts` - Global CLI options.
///
/// # Errors
///
/// Returns an error when fetching, parsing, or the follow-up lookup fails.
pub async fn execute(client: &Client, url: &str, opts: &GlobalOpts) -> Result<Outcome> {
    let target = parse_tracker_target(url)?;
    let (username, id) = target;
    eprintln!("Detected Username: {username}, ID: {id}");

    let cookies = opts.tracker_cookies();
    let response = with_retry(
        || async {
            let request = with_tracker_cookies(client.get(url), cookies.as_deref())?;
            request
                .send()
                .await
                .map_err(classify_request)
                .and_then(|response| {
                    check_http_status(response.status())?;
                    Ok(response)
                })
        },
        3,
    )
    .await
    .map_err(|error| {
        anyhow::anyhow!(
            "Could not fetch the tracker page: {error:#}\n{}",
            tracker_unreachable_hint(&username, id)
        )
    })?;
    let html = response.text().await.context("Failed to read HTML")?;
    let document = Html::parse_document(&html);

    // Only `started_at` positions the DVR lookup: an `ended_at` fallback
    // would silently probe around the stream end and miss the playlist.
    let mut timestamps = Vec::new();
    let data_selector = Selector::parse("div[data-requests]").expect("static selector is valid");

    for element in document.select(&data_selector) {
        if let Some(data) = element.value().attr("data-requests")
            && let Ok(clips) = serde_json::from_str::<Vec<serde_json::Value>>(data)
            && let Some(started) = clips
                .first()
                .and_then(|first| first.get("started_at"))
                .and_then(|value| value.as_str())
        {
            timestamps.push(started.to_string());
        }
    }

    if timestamps.is_empty() {
        // Scoped to article/main so a footer or "last updated" stamp is not
        // mistaken for the stream start.
        let time_selector = Selector::parse("article time[datetime], main time[datetime]")
            .expect("static selector is valid");
        for element in document.select(&time_selector) {
            if let Some(datetime) = element.value().attr("datetime") {
                timestamps.push(datetime.to_string());
                break;
            }
        }
    }

    if timestamps.is_empty() {
        let time_selector = Selector::parse("time[datetime]").expect("static selector is valid");
        for element in document.select(&time_selector) {
            if let Some(datetime) = element.value().attr("datetime") {
                timestamps.push(datetime.to_string());
                break;
            }
        }
        if !timestamps.is_empty() {
            eprintln!(
                "Warning: fell back to the first <time> on the page; it may be unrelated. \
                 Verify the result, or run `bruteforce` around it."
            );
        }
    }

    if timestamps.is_empty() {
        anyhow::bail!(
            "Could not extract timestamps from the provided URL.\n{}",
            tracker_unreachable_hint(&username, id)
        );
    }

    eprintln!("Extracted timestamps: {timestamps:?}");
    eprintln!("Running Exact search around the extracted timestamp...");
    let start = parse_timestamp(&timestamps[0]).context("Failed to parse extracted timestamp")?;
    exact::execute(client, &username, id, start, opts).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_streamscharts_url() {
        let (username, id) =
            parse_tracker_target("https://streamscharts.com/channels/xqc/streams/12345")
                .expect("valid tracker URL");
        assert_eq!(username, "xqc");
        assert_eq!(id, 12_345);
    }

    #[test]
    fn rejects_twitchtracker_shape() {
        assert!(
            parse_tracker_target("https://twitchtracker.com/arquel/streams/316969565142").is_err()
        );
    }

    #[test]
    fn rejects_host_in_query_string() {
        assert!(parse_tracker_target("https://example.com/?next=streamscharts.com").is_err());
    }

    #[test]
    fn rejects_non_numeric_id() {
        assert!(
            parse_tracker_target("https://streamscharts.com/channels/user/streams/latest").is_err()
        );
    }

    #[test]
    fn rejects_unknown_host() {
        assert!(parse_tracker_target("https://example.com/user/123").is_err());
    }
}
