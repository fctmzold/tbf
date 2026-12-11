use std::collections::HashSet;

use anyhow::{Context, Result};
use futures::stream::{self, StreamExt};
use reqwest::Client;

use crate::cli::{GlobalOpts, VideoType};
use crate::commands::Outcome;
use crate::commands::bruteforce::CONFIRM_THRESHOLD;
use crate::progress::scanning_progress;
use crate::twitch::check::{self, Prober, VodInfo};
use crate::twitch::retry::{check_http_status, classify_request, with_retry};
use crate::twitch::usher::Variant;
use crate::twitch::videos::Video;
use crate::twitch::{gql, tracker, usher, videos};
use crate::util::format_utc;

/// API fan-out cap; token and manifest calls stay polite.
const API_CONCURRENCY: usize = 8;

/// Seconds scanned before a tracker-displayed start.
///
/// Tracker labels are minute-precision and lag the real broadcast start:
/// the spinahalina cases run 214s and 447s early. The lag is one-sided
/// (trackers only record a stream after it starts), so the early side gets
/// 15 minutes while the late side stays small.
const HIDDEN_EARLY: u64 = 900;
/// Seconds scanned after a tracker-displayed start.
///
/// Covers minute truncation of the displayed label; real starts are never
/// meaningfully later than the tracker's first datapoint.
const HIDDEN_LATE: u64 = 60;

/// Seconds scanned either side of a second-precision (exact) start.
///
/// SullyGnome's `started_at` matched the known DVR start to the second in
/// the spinahalina case (1790181753), where the StreamsCharts label was
/// 447s late, so exact starts need only a small window for clock and
/// segment-boundary slack.
const EXACT_EARLY: u64 = 120;
/// Seconds scanned after an exact start.
const EXACT_LATE: u64 = 120;

/// Scan window `(early, late)` in seconds for one tracker start precision.
///
/// # Arguments
///
/// * `precision` - Precision of the stream's recorded start.
///
/// # Returns
///
/// Seconds scanned before and after the recorded start.
fn hidden_window(precision: tracker::StartPrecision) -> (u64, u64) {
    match precision {
        tracker::StartPrecision::Exact => (EXACT_EARLY, EXACT_LATE),
        tracker::StartPrecision::MinuteLabel => (HIDDEN_EARLY, HIDDEN_LATE),
    }
}

/// Number of timestamps scanned for one start precision.
///
/// # Arguments
///
/// * `precision` - Precision of the stream's recorded start.
///
/// # Returns
///
/// `early + late + 1` for the precision's window.
fn hidden_window_len(precision: tracker::StartPrecision) -> u64 {
    let (early, late) = hidden_window(precision);
    early.saturating_add(late).saturating_add(1)
}

/// Resolve one video to its playable variant playlists.
///
/// A 403 means the video is restricted and yields `None`; other failures
/// are errors so rate limits never look like missing VODs.
///
/// # Arguments
///
/// * `client` - Shared HTTP client.
/// * `video` - Listed channel video.
///
/// # Returns
///
/// Variant playlists, or `None` when unavailable or restricted.
///
/// # Errors
///
/// Returns an error when the token or manifest request fails at the
/// transport level.
async fn resolve_video(client: &Client, video: &Video) -> Result<Option<Vec<Variant>>> {
    let Some((token, signature)) = gql::get_vod_token(client, &video.id).await? else {
        return Ok(None);
    };
    let manifest = usher::vod_manifest_url(&video.id, &signature, &token)?;
    let response = with_retry(
        || async {
            let response = client
                .get(&manifest)
                .send()
                .await
                .map_err(classify_request)?;
            if response.status() == reqwest::StatusCode::FORBIDDEN {
                return Ok(None);
            }
            check_http_status(response.status())?;
            Ok(Some(response))
        },
        3,
    )
    .await
    .context("VOD manifest request failed")?;
    let Some(response) = response else {
        return Ok(None);
    };
    let body = response
        .text()
        .await
        .context("Failed to read VOD manifest")?;
    let variants = usher::variant_playlists(&body);
    Ok(if variants.is_empty() {
        None
    } else {
        Some(variants)
    })
}

/// Render one video with its variants as a JSON line.
///
/// # Arguments
///
/// * `video` - Listed channel video.
/// * `variants` - Resolved playable variants, possibly empty.
fn video_json(video: &Video, variants: &[Variant]) -> serde_json::Value {
    serde_json::json!({
        "id": video.id,
        "title": video.title,
        "published_at": video.published_at,
        "duration_seconds": video.duration_seconds,
        "view_count": video.view_count,
        "game": video.game_name,
        "url": video.url(),
        "variants": variants.iter().map(|variant| serde_json::json!({
            "label": variant.label,
            "url": variant.url,
        })).collect::<Vec<_>>(),
    })
}

/// Print one video with its variant playlists.
///
/// Piped or minimal output carries only variant URLs; interactive terminals
/// get the rich block. Shared by the public listing and hidden hits so both
/// honor `--json` and `--simple` identically.
///
/// # Arguments
///
/// * `progress` - Active progress bar, if any.
/// * `video` - Video (or hidden stream) metadata.
/// * `variants` - Playable playlists, never empty here.
/// * `opts` - Global CLI options controlling output.
/// * `urls_only` - Print bare URLs instead of rich blocks.
fn print_video_with_variants(
    progress: Option<&indicatif::ProgressBar>,
    video: &Video,
    variants: &[Variant],
    opts: &GlobalOpts,
    urls_only: bool,
) {
    if opts.json {
        crate::report::stdout_line(progress, &video_json(video, variants).to_string());
        return;
    }
    if urls_only {
        for variant in variants {
            crate::report::stdout_line(progress, &variant.url);
        }
        return;
    }
    let mut message = format!(
        "{}\n  Link: {}\n  Duration: {}   Views: {}   Game: {}",
        video.summary(),
        video.url(),
        videos::format_duration(video.duration_seconds),
        video
            .view_count
            .map(|views| views.to_string())
            .unwrap_or_else(|| "-".to_string()),
        video.game_name.as_deref().unwrap_or("-")
    );
    for variant in variants {
        message.push_str(&format!("\n  [{}] {}", variant.label, variant.url));
    }
    crate::report::stdout_line(progress, &message);
}

/// Estimate chunked-first HEAD probes for a hidden history.
///
/// Quality expansion on a hit adds at most hosts × (qualities − 1) extra
/// probes per found stream; the confirmation gate intentionally bounds the
/// common no-hit cost rather than the absolute worst case.
///
/// # Arguments
///
/// * `streams` - Tracker streams to probe, each with its start precision.
/// * `hosts` - CDN hosts probed per timestamp.
///
/// # Returns
///
/// Approximate probe count for the confirmation gate.
fn hidden_estimate(streams: &[tracker::TrackerStream], hosts: u64) -> u64 {
    streams
        .iter()
        .map(|stream| hidden_window_len(stream.precision))
        .fold(0_u64, u64::saturating_add)
        .saturating_mul(hosts.max(1))
}

/// Inputs for one hidden-stream scan.
struct HiddenTarget<'a> {
    /// Prober bounding concurrent requests.
    prober: &'a Prober,
    /// Channel login name for URL hashing.
    username: &'a str,
    /// Broadcast ID from the tracker stream URL.
    id: u64,
    /// Tracker-displayed start as Unix seconds.
    base: i64,
    /// Seconds scanned before `base`.
    early: u64,
    /// Seconds scanned after `base`.
    late: u64,
    /// Ordered `buffered` window bounding timestamp tasks.
    tasks: usize,
    /// Progress bar ticked per probed timestamp, if any.
    progress: Option<indicatif::ProgressBar>,
}

/// Scan around one tracker start for the first DVR hit.
///
/// Probes `chunked` first at each offset (closest to the displayed time
/// first) and expands to all qualities only on a hit, so misses cost one
/// host round and hits return every variant without double probing.
///
/// # Arguments
///
/// * `target` - Prober, channel, broadcast ID, base time, scan sides,
///   task window, and progress bar.
///
/// # Returns
///
/// The hit timestamp with its playlists (if any), plus failed and total
/// HEAD probe counts. A total failure (every probe failed) lets the caller
/// report a network error instead of a clean miss.
async fn scan_hidden_stream(target: HiddenTarget<'_>) -> (Option<(i64, Vec<VodInfo>)>, u64, u64) {
    let HiddenTarget {
        prober,
        username,
        id,
        base,
        early,
        late,
        tasks,
        progress,
    } = target;
    let hosts = prober.host_count() as u64;
    let max_delta = early.max(late);
    let offsets = std::iter::once(0).chain((1..=max_delta).flat_map(|delta| {
        let delta = delta as i64;
        [delta, -delta]
            .into_iter()
            .filter(|offset| *offset <= late as i64 && -*offset <= early as i64)
    }));
    let mut results = stream::iter(offsets)
        .map(|offset| {
            let prober = prober.clone();
            let username = username.to_string();
            let progress = progress.clone();
            async move {
                let timestamp = base.saturating_add(offset);
                let chunked =
                    check::check_qualities(&prober, &username, id, timestamp, &["chunked"]).await;
                if let Some(bar) = &progress {
                    bar.inc(1);
                }
                if chunked.hits.is_empty() {
                    return (timestamp, None, chunked.failed, hosts);
                }
                let rest = check::check_qualities(
                    &prober,
                    &username,
                    id,
                    timestamp,
                    &check::QUALITIES[1..],
                )
                .await;
                let probes = hosts.saturating_add(
                    hosts.saturating_mul(check::QUALITIES.len().saturating_sub(1) as u64),
                );
                let mut hits = chunked.hits;
                let failed = chunked.failed + rest.failed;
                hits.extend(rest.hits);
                (timestamp, Some(hits), failed, probes)
            }
        })
        .buffered(tasks.max(1));

    let mut failed_total = 0_u64;
    let mut probe_total = 0_u64;
    while let Some((timestamp, hits, failed, probes)) = results.next().await {
        probe_total += probes;
        failed_total += failed;
        if let Some(hits) = hits {
            return (Some((timestamp, hits)), failed_total, probe_total);
        }
    }
    (None, failed_total, probe_total)
}

/// Inputs for one channel VOD listing.
pub struct VodsTarget<'a> {
    /// Channel login name.
    pub username: &'a str,
    /// Kind of videos to list.
    pub video_type: VideoType,
    /// Skip the large hidden-history confirmation.
    pub yes: bool,
    /// Months of tracker history to scan for hidden VODs.
    pub months: u32,
    /// Enabled tracker sources; empty means all three.
    pub sources: &'a [tracker::TrackerSource],
}

/// List a channel's VODs with playable playlist links.
///
/// Public videos resolve through their VOD playback token to the Usher
/// master manifest. Channels that hide VODs list nothing on Twitch, so a
/// second phase enumerates the target's tracker history (SullyGnome,
/// StreamsCharts, and TwitchTracker merged by broadcast ID) and probes
/// the CDN for hidden `index-dvr.m3u8` playlists the same way `exact` does.
///
/// # Arguments
///
/// * `client` - Shared HTTP client.
/// * `target` - Username, video kind, confirmation bypass, and history depth.
/// * `opts` - Global CLI options controlling progress output.
///
/// # Errors
///
/// Returns an error when the video listing cannot be fetched, confirmation
/// is missing for a huge hidden history, or every probe failed and no
/// reliable answer exists.
pub async fn execute(
    client: &Client,
    target: VodsTarget<'_>,
    opts: &GlobalOpts,
) -> Result<Outcome> {
    let VodsTarget {
        username,
        video_type,
        yes,
        months,
        sources,
    } = target;
    let username = username.to_lowercase();
    eprintln!("Fetching VOD list for '{username}'...");

    let all = videos::fetch_all_videos(client, &username, video_type.api_value())
        .await
        .context("Failed to fetch channel videos")?;
    if all.is_empty() {
        eprintln!("No public videos listed for '{username}'.");
    } else {
        eprintln!("Found {} videos.", all.len());
    }
    let total = all.len() as u64;

    // Piped or minimal output carries only variant URLs; the rich blocks
    // below stay on interactive terminals.
    let urls_only = opts.simple || !std::io::IsTerminal::is_terminal(&std::io::stdout());

    // No progress widget for an empty listing: a zero-length bar draws oddly.
    let progress = if total == 0 {
        None
    } else {
        scanning_progress(
            total,
            "Resolving VOD playlists...",
            opts.simple,
            opts.progressbar,
        )
    };

    // `buffered` preserves listing order, so each result prints as it
    // arrives instead of after every lookup finishes.
    let mut results = stream::iter(all)
        .map(|video| {
            let client = client.clone();
            let progress = progress.clone();
            async move {
                let result = resolve_video(&client, &video).await;
                if let Some(bar) = &progress {
                    bar.inc(1);
                }
                (video, result)
            }
        })
        .buffered(API_CONCURRENCY);

    let mut with_playlist = 0_u64;
    let mut failed = 0_u64;
    let mut public_hit_ids = HashSet::new();
    while let Some((video, result)) = results.next().await {
        match result {
            Ok(Some(variants)) => {
                with_playlist += 1;
                public_hit_ids.insert(video.id.clone());
                print_video_with_variants(progress.as_ref(), &video, &variants, opts, urls_only);
            }
            Ok(None) => {
                if opts.json {
                    crate::report::stdout_line(
                        progress.as_ref(),
                        &video_json(&video, &[]).to_string(),
                    );
                } else if !urls_only {
                    crate::report::stdout_line(
                        progress.as_ref(),
                        &format!(
                            "{}\n  Link: {}\n  No playable playlist found.",
                            video.summary(),
                            video.url()
                        ),
                    );
                }
            }
            Err(error) => {
                failed += 1;
                if opts.json {
                    crate::report::stdout_line(
                        progress.as_ref(),
                        &serde_json::json!({"id": video.id, "error": format!("{error:#}")})
                            .to_string(),
                    );
                } else if !urls_only {
                    crate::report::note(
                        progress.as_ref(),
                        format!("{}\n  Lookup failed: {error:#}", video.summary()),
                    );
                }
            }
        }
    }
    drop(results);

    if let Some(bar) = &progress {
        bar.finish_with_message("Scan complete");
    }
    if with_playlist > 0 || total > 0 {
        eprintln!("{with_playlist} videos with playable playlists.");
    }
    if failed > 0 {
        eprintln!("Warning: {failed} lookups failed; some playlists may be missing.");
    }

    // Hidden phase: tracker enumeration plus CDN probing. Twitch lists
    // nothing for hidden channels, but the trackers still show broadcast
    // IDs with start times that position the DVR lookup.
    let prober = Prober::with_hosts(client.clone(), usize::from(opts.threads), opts.cdn_hosts());
    let mut hidden_found = 0_u64;
    let mut hidden_failed = 0_u64;
    let mut hidden_probed = 0_u64;
    match tracker::fetch_hidden_history(
        client,
        &username,
        tracker::history_cutoff_months(chrono::Utc::now().timestamp(), months),
        opts.tracker_cookies().as_deref(),
        sources,
    )
    .await
    {
        Ok(history) => {
            eprintln!(
                "Tracker history: {} streams (SullyGnome {}, StreamsCharts {}, TwitchTracker {}).",
                history.streams.len(),
                history.sully_count,
                history.streamscharts_count,
                history.twitchtracker_count
            );
            for error in &history.source_errors {
                eprintln!("Warning: {error}; continuing with the other trackers.");
            }
            if history.streamscharts_overview_only {
                eprintln!(
                    "Warning: only the StreamsCharts overview was reachable; \
                     the other trackers gave no history. Set --cookies or \
                     TBF_COOKIES from a browser to unlock the full \
                     StreamsCharts listing; older hidden VODs otherwise need \
                     `exact <user> <broadcast-id> <start>`."
                );
            }
            if history.truncated_by_page_limit {
                eprintln!(
                    "Warning: reached the tracker page limit before the history cutoff; \
                     older hidden VODs may be missing."
                );
            }
            let streams: Vec<_> = history
                .streams
                .into_iter()
                .filter(|stream| !public_hit_ids.contains(&stream.id.to_string()))
                .collect();
            // Count before iterating: months of history fan out to thousands
            // of probes per stream, so large histories need confirmation
            // exactly like bruteforce ranges do.
            let estimate = hidden_estimate(&streams, prober.host_count() as u64);
            if !yes && estimate > CONFIRM_THRESHOLD {
                // Public hits already printed stay hits: refusing here must
                // not turn them into an error exit.
                if with_playlist > 0 {
                    eprintln!(
                        "Skipping hidden-VOD scan (about {estimate} requests); \
                         rerun with --yes to include hidden history."
                    );
                    return Ok(Outcome::Found);
                }
                anyhow::bail!(
                    "This scan implies about {estimate} requests. Rerun with --yes to proceed."
                );
            }
            if !streams.is_empty() {
                eprintln!(
                    "Probing {} streams from the last {} months for hidden DVR playlists around their tracker starts...",
                    streams.len(),
                    months,
                );
                let window_total = streams
                    .iter()
                    .map(|stream| hidden_window_len(stream.precision))
                    .fold(0_u64, u64::saturating_add);
                let hidden_progress = scanning_progress(
                    window_total,
                    "Probing hidden DVR playlists...",
                    opts.simple,
                    opts.progressbar,
                );
                let tasks = usize::from(opts.threads).max(1);
                let checked = streams.len();
                for stream in streams {
                    // One stderr line per stream so a missing broadcast ID is
                    // visibly attempted, never silently skipped.
                    crate::report::note(
                        hidden_progress.as_ref(),
                        format!("Probing hidden stream {} ({})...", stream.id, stream.label),
                    );
                    let (early, late) = hidden_window(stream.precision);
                    let target = HiddenTarget {
                        prober: &prober,
                        username: &username,
                        id: stream.id,
                        base: stream.base_timestamp,
                        early,
                        late,
                        tasks,
                        progress: hidden_progress.clone(),
                    };
                    let (hit, failed_probes, probed) = scan_hidden_stream(target).await;
                    hidden_probed += probed;
                    hidden_failed += failed_probes;
                    let Some((timestamp, hits)) = hit else {
                        continue;
                    };
                    hidden_found += 1;
                    let variants: Vec<Variant> = hits
                        .iter()
                        .map(|info| Variant {
                            url: info.playlist_url.clone(),
                            label: info.quality.clone(),
                        })
                        .collect();
                    let video = Video {
                        id: stream.id.to_string(),
                        title: Some(format!("Hidden stream ({})", stream.label)),
                        published_at: Some(format_utc(timestamp)),
                        duration_seconds: None,
                        view_count: None,
                        game_name: None,
                    };
                    print_video_with_variants(
                        hidden_progress.as_ref(),
                        &video,
                        &variants,
                        opts,
                        urls_only,
                    );
                }
                if let Some(bar) = &hidden_progress {
                    bar.finish_with_message("Scan complete");
                }
                if hidden_found > 0 {
                    eprintln!(
                        "{hidden_found} hidden streams with DVR playlists (checked {checked})."
                    );
                } else {
                    eprintln!("No hidden DVR playlists found (checked {checked}).");
                }
                if hidden_failed > 0 {
                    eprintln!(
                        "Warning: {hidden_failed} hidden probes failed; results may be incomplete."
                    );
                }
            } else if with_playlist == 0 {
                eprintln!("No tracker streams found in the last {} months.", months);
            }
        }
        Err(error) => {
            eprintln!("Warning: hidden VOD lookup via trackers failed: {error:#}");
        }
    }

    if with_playlist == 0 && hidden_found == 0 {
        let public_exhausted = total > 0 && failed == total;
        let hidden_exhausted = hidden_probed > 0 && hidden_failed == hidden_probed;
        let anything_probed = total > 0 || hidden_probed > 0;
        if anything_probed
            && (total == 0 || public_exhausted)
            && (hidden_probed == 0 || hidden_exhausted)
        {
            anyhow::bail!("All lookups failed; check your connection and try again.");
        }
        eprintln!("Could not find any available VODs.");
        crate::report::hint(
            "for hidden VODs, run `exact <user> <broadcast-id> <start>` with a broadcast ID and start time from StreamsCharts, SullyGnome, or TwitchTracker",
        );
        return Ok(Outcome::NotFound);
    }
    Ok(Outcome::Found)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn hidden_scan_finds_gated_timestamp() {
        use crate::testutil::serve_gated;

        let base = 1_790_752_835_i64;
        // Loopback answers 200 only for the real timestamp; the displayed
        // base is 120s late, inside the early side of the scan window.
        let server = serve_gated(base);
        let prober = Prober::with_hosts(Client::new(), 8, [server]);
        let target = HiddenTarget {
            prober: &prober,
            username: "arquel",
            id: 1,
            base: base + 120,
            early: 150,
            late: 60,
            tasks: 8,
            progress: None,
        };
        let (hit, _, probed) = scan_hidden_stream(target).await;
        let (timestamp, hits) = hit.expect("gated timestamp hits");
        assert_eq!(timestamp, base);
        assert!(!hits.is_empty());
        assert!(probed > 0);
    }

    #[tokio::test]
    async fn hidden_scan_finds_older_spinahalina_lag() {
        use crate::testutil::serve_gated;

        // Older spinahalina VOD: displayed base 447s after the real start.
        let real = 1_790_181_753_i64;
        let server = serve_gated(real);
        let prober = Prober::with_hosts(Client::new(), 8, [server]);
        let target = HiddenTarget {
            prober: &prober,
            username: "spinahalina",
            id: 316_973_354_580,
            base: real + 447,
            early: HIDDEN_EARLY,
            late: HIDDEN_LATE,
            tasks: 8,
            progress: None,
        };
        let (hit, _, _) = scan_hidden_stream(target).await;
        let (timestamp, hits) = hit.expect("447s-early hit");
        assert_eq!(timestamp, real);
        assert!(!hits.is_empty());
    }

    #[test]
    fn hidden_estimate_counts_history_probes() {
        fn stream(precision: tracker::StartPrecision) -> tracker::TrackerStream {
            tracker::TrackerStream {
                id: 1,
                label: String::new(),
                base_timestamp: 0,
                precision,
            }
        }
        // Five recent minute-label streams stay under the threshold
        // (chunked only): 5 * 961 * 4 hosts.
        let five_labels: Vec<_> = (0..5)
            .map(|_| stream(tracker::StartPrecision::MinuteLabel))
            .collect();
        assert_eq!(hidden_estimate(&five_labels, 4), 5 * 961 * 4);
        assert!(hidden_estimate(&five_labels, 4) <= CONFIRM_THRESHOLD);
        // Three months of daily minute-label streams need confirmation.
        let ninety_labels: Vec<_> = (0..90)
            .map(|_| stream(tracker::StartPrecision::MinuteLabel))
            .collect();
        assert!(hidden_estimate(&ninety_labels, 4) > CONFIRM_THRESHOLD);
        // Exact starts scan a far smaller window per stream.
        let ninety_exact: Vec<_> = (0..90)
            .map(|_| stream(tracker::StartPrecision::Exact))
            .collect();
        assert_eq!(
            hidden_estimate(&ninety_exact, 4),
            90 * (EXACT_EARLY + EXACT_LATE + 1) * 4
        );
        assert!(hidden_estimate(&ninety_exact, 4) < hidden_estimate(&ninety_labels, 4));
        // Mixed histories sum per-stream windows.
        let mut mixed = five_labels.clone();
        mixed.push(stream(tracker::StartPrecision::Exact));
        assert_eq!(
            hidden_estimate(&mixed, 4),
            hidden_estimate(&five_labels, 4) + (EXACT_EARLY + EXACT_LATE + 1) * 4
        );
    }

    #[test]
    fn hidden_offsets_cover_example_lags() {
        // spinahalina lags: 214s (newer) and 447s (older) early.
        let max_delta = HIDDEN_EARLY.max(HIDDEN_LATE);
        let offsets: Vec<i64> = std::iter::once(0)
            .chain((1..=max_delta).flat_map(|delta| {
                let delta = delta as i64;
                [delta, -delta].into_iter().filter(|offset| {
                    *offset <= HIDDEN_LATE as i64 && -*offset <= HIDDEN_EARLY as i64
                })
            }))
            .collect();
        assert_eq!(offsets.len() as u64, HIDDEN_EARLY + HIDDEN_LATE + 1);
        assert!(offsets.contains(&-214));
        assert!(offsets.contains(&-447));
    }

    #[tokio::test]
    async fn hidden_scan_misses_without_target() {
        use crate::testutil::serve_gated;

        let server = serve_gated(9_999_999_999);
        let prober = Prober::with_hosts(Client::new(), 8, [server]);
        let target = HiddenTarget {
            prober: &prober,
            username: "arquel",
            id: 1,
            base: 1_790_752_835,
            early: 5,
            late: 5,
            tasks: 8,
            progress: None,
        };
        let (hit, _, _) = scan_hidden_stream(target).await;
        assert!(hit.is_none());
    }
}
