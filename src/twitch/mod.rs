//! Twitch API clients and CDN probing.
//!
//! Rotation-sensitive values live here; when Twitch changes something, this
//! is the checklist:
//!
//! * `videos::VIDEO_TOWER_HASH` — persisted-query hash for channel video
//!   listings. Symptom of rotation: `PersistedQueryNotFound` errors or
//!   sudden empty listings for channels with VODs.
//! * [`gql::GQL_CLIENT_ID`] and the persisted-query client ID in `videos` —
//!   public third-party IDs Twitch whitelists per operation. Symptom: API
//!   errors where `reject_api_errors` fires.
//! * [`cdns::DEFAULT_CDNS`] — probed CDN hosts go stale; remove dead hosts
//!   and update the verification date in the doc comment.
//! * [`sully`] table API path/fields and [`twitchtracker`] listing markup —
//!   both are undocumented third-party pages; a site redesign shows up as
//!   empty histories or "carried no channel ID" / unparsable-page errors
//!   while the StreamsCharts sources keep working.
//!
//! The two client IDs are public and intentionally different; they are not
//! secrets and must not be merged or moved to `.env`.
pub mod cdns;
pub mod check;
pub mod gql;
pub mod retry;
pub mod sully;
pub mod tracker;
pub mod twitchtracker;
pub mod usher;
pub mod videos;
