//! Schedule models for recurring jobs
//!
//! This module defines the models for cron-like job scheduling.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::FromRow;
use validator::Validate;

/// A scheduled/recurring job definition
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct Schedule {
    /// Unique schedule ID
    pub id: String,
    /// Organization ID (for RLS)
    pub organization_id: String,
    /// Human-readable name for the schedule
    pub name: String,
    /// Optional description
    pub description: Option<String>,
    /// Cron expression (e.g., "0 */5 * * * *" for every 5 minutes)
    pub cron_expression: String,
    /// Timezone for the cron expression
    pub timezone: String,
    /// Target queue name
    pub queue_name: String,
    /// Job payload template (JSON)
    pub payload_template: serde_json::Value,
    /// Job priority
    pub priority: i32,
    /// Max retries for scheduled jobs
    pub max_retries: i32,
    /// Timeout in seconds
    pub timeout_seconds: i32,
    /// Whether the schedule is active
    pub is_active: bool,
    /// Last time a job was created from this schedule
    pub last_run_at: Option<DateTime<Utc>>,
    /// Next scheduled run time
    pub next_run_at: Option<DateTime<Utc>>,
    /// Number of times this schedule has triggered
    pub run_count: i64,
    /// Optional tags for the created jobs
    pub tags: Option<serde_json::Value>,
    /// Optional metadata
    pub metadata: Option<serde_json::Value>,
    /// Created at
    pub created_at: DateTime<Utc>,
    /// Updated at
    pub updated_at: DateTime<Utc>,
}

/// Validate payload template size (for required field)
fn validate_payload_template_size_required(
    payload: &serde_json::Value,
) -> Result<(), validator::ValidationError> {
    let json_str = serde_json::to_string(payload).unwrap_or_default();
    if json_str.len() > 1024 * 1024 {
        // 1MB
        let mut err = validator::ValidationError::new("payload_template_too_large");
        err.message = Some(std::borrow::Cow::Borrowed(
            "Payload template too large (max 1MB)",
        ));
        return Err(err);
    }
    Ok(())
}

/// Validate timezone string
fn validate_timezone(timezone: &str) -> Result<(), validator::ValidationError> {
    // Validate against the FULL IANA database via chrono-tz — the same engine the scheduler
    // uses in `next_run_after_in_timezone`. A previous hardcoded ~30-zone allow-list rejected
    // valid zones the scheduler could actually honor (e.g. "Europe/Kyiv"), so validation and
    // execution disagreed. This keeps them in lockstep.
    let tz = timezone.trim();

    // Full IANA names (covers UTC, GMT, Etc/GMT±N, and every region/city).
    if tz.parse::<chrono_tz::Tz>().is_ok() {
        return Ok(());
    }

    // Fixed UTC offsets like "+05:30" / "-08:00" (honored by the scheduler's parse_fixed_offset).
    if parse_fixed_offset(tz).is_some() {
        return Ok(());
    }

    let mut err = validator::ValidationError::new("invalid_timezone");
    err.message = Some(std::borrow::Cow::Borrowed(
        "Invalid timezone. Use an IANA name like 'UTC' or 'America/New_York', or a fixed offset like '+05:30'.",
    ));
    Err(err)
}

/// Request to create a new schedule
#[derive(Debug, Deserialize, Validate)]
pub struct CreateScheduleRequest {
    /// Human-readable name
    #[validate(length(min = 1, max = 255, message = "Name must be 1-255 characters"))]
    #[validate(custom(function = "super::job::validate_no_nul"))]
    pub name: String,
    /// Optional description
    #[validate(length(max = 1000, message = "Description must be at most 1000 characters"))]
    #[validate(custom(function = "super::job::validate_no_nul"))]
    pub description: Option<String>,
    /// Cron expression
    #[validate(length(min = 9, max = 100, message = "Invalid cron expression length"))]
    pub cron_expression: String,
    /// Timezone (defaults to UTC)
    /// Now validated against allowed timezone values
    #[validate(custom(function = "validate_timezone"))]
    pub timezone: Option<String>,
    /// Target queue. Same limit and character set as `POST /jobs`: a schedule
    /// whose queue claim will reject must not be stored.
    #[validate(length(min = 1, max = 100, message = "Queue name must be 1-100 characters"))]
    #[validate(custom(function = "validate_schedule_queue_name"))]
    pub queue_name: String,
    /// Payload template (max 1MB)
    /// Now validated for size
    #[validate(custom(function = "validate_payload_template_size_required"))]
    #[validate(custom(function = "super::job::validate_json_no_nul"))]
    pub payload_template: serde_json::Value,
    /// Priority (default 0)
    #[validate(range(min = -100, max = 100, message = "Priority must be -100 to 100"))]
    pub priority: Option<i32>,
    /// Max retries (default 3)
    #[validate(range(min = 0, max = 100, message = "Max retries must be 0-100"))]
    pub max_retries: Option<i32>,
    /// Timeout seconds (default 300)
    #[validate(range(min = 1, max = 86400, message = "Timeout must be 1-86400 seconds"))]
    pub timeout_seconds: Option<i32>,
    /// Tags for jobs
    #[validate(custom(function = "validate_copied_size"))]
    #[validate(custom(function = "super::job::validate_json_no_nul"))]
    pub tags: Option<serde_json::Value>,
    /// Additional metadata
    #[validate(custom(function = "validate_copied_size"))]
    #[validate(custom(function = "super::job::validate_json_no_nul"))]
    pub metadata: Option<serde_json::Value>,
}

/// Response after creating a schedule
#[derive(Debug, Serialize)]
pub struct CreateScheduleResponse {
    pub id: String,
    pub name: String,
    pub cron_expression: String,
    pub next_run_at: Option<DateTime<Utc>>,
}

/// Tags are copied into every job, which may have 64 KB of them.
fn validate_copied_size(value: &serde_json::Value) -> Result<(), validator::ValidationError> {
    const MAX_BYTES: usize = 64 * 1024;
    if serde_json::to_string(value).unwrap_or_default().len() > MAX_BYTES {
        let mut err = validator::ValidationError::new("too_large");
        err.message = Some("Tags and metadata must be at most 64 KB each".into());
        return Err(err);
    }
    Ok(())
}

fn validate_schedule_queue_name(name: &str) -> Result<(), validator::ValidationError> {
    super::job::validate_queue_name_chars(name)
}

/// Validate optional timezone string
fn validate_optional_timezone(timezone: &str) -> Result<(), validator::ValidationError> {
    validate_timezone(timezone)
}

/// Maximum payload template size in bytes (1MB)
const MAX_PAYLOAD_TEMPLATE_SIZE: usize = 1024 * 1024;

/// Validate payload template size
fn validate_payload_template_size(
    payload: &serde_json::Value,
) -> Result<(), validator::ValidationError> {
    let json_str = serde_json::to_string(payload).unwrap_or_default();
    if json_str.len() > MAX_PAYLOAD_TEMPLATE_SIZE {
        let mut err = validator::ValidationError::new("payload_template_too_large");
        err.message = Some(std::borrow::Cow::Owned(format!(
            "Payload template too large: {} bytes (max: {} bytes)",
            json_str.len(),
            MAX_PAYLOAD_TEMPLATE_SIZE
        )));
        return Err(err);
    }
    Ok(())
}

/// Maximum error message length
const MAX_ERROR_MESSAGE_LENGTH: usize = 4096;

/// Request to update a schedule
///
#[derive(Debug, Deserialize, Validate)]
pub struct UpdateScheduleRequest {
    /// Human-readable name
    #[validate(length(min = 1, max = 255, message = "Name must be 1-255 characters"))]
    #[validate(custom(function = "super::job::validate_no_nul"))]
    pub name: Option<String>,
    /// Optional description
    #[validate(length(max = 1000, message = "Description must be at most 1000 characters"))]
    #[validate(custom(function = "super::job::validate_no_nul"))]
    pub description: Option<String>,
    /// Cron expression
    #[validate(length(min = 9, max = 100, message = "Invalid cron expression length"))]
    pub cron_expression: Option<String>,
    /// Timezone
    /// Now validated against allowed timezone values
    #[validate(custom(function = "validate_optional_timezone"))]
    pub timezone: Option<String>,
    /// Payload template
    /// Now validated for size
    #[validate(custom(function = "validate_payload_template_size"))]
    #[validate(custom(function = "super::job::validate_json_no_nul"))]
    pub payload_template: Option<serde_json::Value>,
    /// Priority
    #[validate(range(min = -100, max = 100, message = "Priority must be -100 to 100"))]
    pub priority: Option<i32>,
    /// Max retries
    #[validate(range(min = 0, max = 100, message = "Max retries must be 0-100"))]
    pub max_retries: Option<i32>,
    /// Timeout seconds
    #[validate(range(min = 1, max = 86400, message = "Timeout must be 1-86400 seconds"))]
    pub timeout_seconds: Option<i32>,
    /// Whether active
    pub is_active: Option<bool>,
    /// Move the schedule to another queue, by the rules of a new one.
    #[validate(length(min = 1, max = 100, message = "Queue name must be 1-100 characters"))]
    #[validate(custom(function = "validate_schedule_queue_name"))]
    pub queue_name: Option<String>,
    /// Tags
    #[validate(custom(function = "validate_copied_size"))]
    #[validate(custom(function = "super::job::validate_json_no_nul"))]
    pub tags: Option<serde_json::Value>,
    /// Metadata
    #[validate(custom(function = "validate_copied_size"))]
    #[validate(custom(function = "super::job::validate_json_no_nul"))]
    pub metadata: Option<serde_json::Value>,
}

/// Schedule history entry
///
#[derive(Debug, Clone, Serialize, Deserialize, FromRow)]
pub struct ScheduleRun {
    /// Run ID
    pub id: String,
    /// Schedule ID
    pub schedule_id: String,
    /// Created job ID (if successful)
    pub job_id: Option<String>,
    /// Run status
    pub status: String,
    /// Error message if failed (max 4KB - truncated if longer)
    /// Error messages are truncated to MAX_ERROR_MESSAGE_LENGTH
    pub error_message: Option<String>,
    /// When the run started
    pub started_at: DateTime<Utc>,
    /// When the run completed
    pub completed_at: Option<DateTime<Utc>>,
}

impl ScheduleRun {
    /// Truncate error message if too long
    pub fn truncate_error_message(msg: &str) -> String {
        if msg.len() > MAX_ERROR_MESSAGE_LENGTH {
            format!("{}... [truncated]", &msg[..MAX_ERROR_MESSAGE_LENGTH - 15])
        } else {
            msg.to_string()
        }
    }
}

/// Parse a "+HH:MM"/"-HH:MM" timezone string into a FixedOffset.
///
/// These are accepted by the schedule validator alongside IANA names, so the
/// scheduler must be able to honor them too.
fn parse_fixed_offset(s: &str) -> Option<chrono::FixedOffset> {
    let (sign, rest) = match s.as_bytes().first()? {
        b'+' => (1, &s[1..]),
        b'-' => (-1, &s[1..]),
        _ => return None,
    };
    let (h, m) = rest.split_once(':')?;
    let hours: i32 = h.parse().ok()?;
    let minutes: i32 = m.parse().ok()?;
    if hours > 23 || minutes > 59 {
        return None;
    }
    chrono::FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60))
}

/// Parsed cron expression for scheduling
#[derive(Debug, Clone)]
pub struct CronSchedule {
    pub second: CronField,
    pub minute: CronField,
    pub hour: CronField,
    pub day_of_month: CronField,
    pub month: CronField,
    pub day_of_week: CronField,
}

/// A single field in a cron expression
#[derive(Debug, Clone)]
pub enum CronField {
    Any,
    Value(u8),
    Range(u8, u8),
    /// `*/N`. `min` is the field's minimum (0 for sec/min/hour/dow, 1 for
    /// day-of-month and month) so that `*/N` counts from the field minimum as
    /// standard cron requires (e.g. day-of-month `*/2` = 1,3,5,... not 2,4,6,...).
    Step {
        step: u8,
        min: u8,
    },
    List(Vec<u8>),
}

impl CronSchedule {
    /// Parse a cron expression string
    /// Supports: second minute hour day-of-month month day-of-week
    /// Examples:
    /// "0 * * * * *" - every minute
    /// "0 */5 * * * *" - every 5 minutes
    /// "0 0 */2 * * *" - every 2 hours
    /// "0 0 0 * * *" - daily at midnight
    /// "0 0 0 * * 1" - every Monday at midnight
    pub fn parse(expression: &str) -> Result<Self, String> {
        let mut parts: Vec<&str> = expression.split_whitespace().collect();

        // Accept standard 5-field cron (min hour dom mon dow) by defaulting the
        // seconds field to 0, alongside the 6-field (leading seconds) form. Most
        // users — and the SDK README examples — write 5-field cron.
        if parts.len() == 5 {
            parts.insert(0, "0");
        }

        if parts.len() != 6 {
            return Err(format!(
                "expected 5 fields (min hour dom mon dow) or 6 fields (with leading seconds), got {}",
                parts.len()
            ));
        }

        let schedule = CronSchedule {
            second: Self::parse_field(parts[0], 0, 59)?,
            minute: Self::parse_field(parts[1], 0, 59)?,
            hour: Self::parse_field(parts[2], 0, 23)?,
            day_of_month: Self::parse_field(parts[3], 1, 31)?,
            month: Self::parse_field(parts[4], 1, 12)?,
            // Day-of-week accepts 0-7 where both 0 and 7 mean Sunday (standard cron).
            day_of_week: Self::parse_field(parts[5], 0, 7)?,
        };
        // Every field is in bounds on its own, but `0 0 30 2 *` (Feb 30) or
        // `0 0 31 4 *` (Apr 31) still name a day that never exists. Such a
        // schedule used to be accepted with `next_run_at: null` and never fire.
        if !schedule.has_reachable_date() {
            return Err(
                "day-of-month never occurs in the selected month(s) (e.g. February 30), so the schedule would never run"
                    .to_string(),
            );
        }
        Ok(schedule)
    }

    /// Whether the day-of-month and day-of-week fields are restricted, in Vixie
    /// cron's sense: a field starting with `*` (`*` itself, or a step such as
    /// `*/2`) is unrestricted.
    fn day_fields_restricted(&self) -> (bool, bool) {
        let restricted =
            |field: &CronField| !matches!(field, CronField::Any | CronField::Step { .. });
        (
            restricted(&self.day_of_month),
            restricted(&self.day_of_week),
        )
    }

    /// Cheap check that some calendar date can ever match, so an impossible
    /// date is caught without scanning a year of candidate instants.
    ///
    /// Only a restricted day-of-month ANDed with an unrestricted day-of-week can
    /// be impossible: an unrestricted day-of-month always includes the 1st, a
    /// restricted day-of-week (OR) matches some day of every month, and an
    /// unrestricted day-of-week always includes Sunday, which every date
    /// (Feb 29 too) eventually is.
    pub fn has_reachable_date(&self) -> bool {
        const DAYS_IN_MONTH: [u8; 12] = [31, 29, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
        let (dom_restricted, dow_restricted) = self.day_fields_restricted();
        if !dom_restricted || dow_restricted {
            return true;
        }
        (1..=12u8)
            .filter(|month| Self::field_matches(&self.month, *month))
            .any(|month| {
                (1..=DAYS_IN_MONTH[month as usize - 1])
                    .any(|day| Self::field_matches(&self.day_of_month, day))
            })
    }

    fn parse_field(field: &str, min: u8, max: u8) -> Result<CronField, String> {
        if field == "*" {
            return Ok(CronField::Any);
        }

        // Handle step values (*/5)
        if let Some(step) = field.strip_prefix("*/") {
            let step: u8 = step
                .parse()
                .map_err(|_| format!("Invalid step value: {}", step))?;
            // Step value of 0 would cause infinite loop (value % 0 = panic)
            // and step=1 with certain values could cause very long iterations
            if step == 0 {
                return Err("Step value cannot be 0 - would cause infinite loop".to_string());
            }
            if step > max {
                return Err(format!(
                    "Step value {} exceeds maximum {} for this field",
                    step, max
                ));
            }
            return Ok(CronField::Step { step, min });
        }

        // Handle ranges (1-5)
        if field.contains('-') {
            let parts: Vec<&str> = field.split('-').collect();
            if parts.len() != 2 {
                return Err(format!("Invalid range: {}", field));
            }
            let start: u8 = parts[0]
                .parse()
                .map_err(|_| format!("Invalid range start: {}", parts[0]))?;
            let end: u8 = parts[1]
                .parse()
                .map_err(|_| format!("Invalid range end: {}", parts[1]))?;
            if start > end || start < min || end > max {
                return Err(format!("Range out of bounds: {}-{}", start, end));
            }
            return Ok(CronField::Range(start, end));
        }

        // Handle lists (1,3,5)
        if field.contains(',') {
            let values: Result<Vec<u8>, _> = field.split(',').map(|v| v.parse::<u8>()).collect();
            let values = values.map_err(|_| format!("Invalid list value in: {}", field))?;
            for &v in &values {
                if v < min || v > max {
                    return Err(format!("List value out of bounds: {}", v));
                }
            }
            return Ok(CronField::List(values));
        }

        // Single value
        let value: u8 = field
            .parse()
            .map_err(|_| format!("Invalid field value: {}", field))?;
        if value < min || value > max {
            return Err(format!("Value out of bounds: {}", value));
        }
        Ok(CronField::Value(value))
    }

    /// Check if a field matches a value
    fn field_matches(field: &CronField, value: u8) -> bool {
        match field {
            CronField::Any => true,
            CronField::Value(v) => *v == value,
            CronField::Range(start, end) => value >= *start && value <= *end,
            // Standard cron: `*/N` fires at min, min+N, min+2N, ... within the
            // field range. Counting from `min` is required for day-of-month and
            // month (min=1); counting from 0 there fires on the wrong dates.
            CronField::Step { step, min } => value >= *min && (value - *min).is_multiple_of(*step),
            CronField::List(values) => values.contains(&value),
        }
    }

    /// Calculate the next run time from a given time (UTC wall clock)
    pub fn next_run_after(&self, after: DateTime<Utc>) -> Option<DateTime<Utc>> {
        self.next_run_after_tz(after, &Utc)
    }

    /// Calculate the next run time evaluating the cron fields against the wall
    /// clock of `timezone` (an IANA name like "America/New_York" or a fixed
    /// offset like "+05:30"), returning the result in UTC.
    ///
    /// Unrecognized/empty timezones fall back to UTC with a warning — a
    /// mis-stored timezone must degrade to the previous behavior, not stop the
    /// schedule.
    pub fn next_run_after_in_timezone(
        &self,
        after: DateTime<Utc>,
        timezone: &str,
    ) -> Option<DateTime<Utc>> {
        let tz = timezone.trim();
        if tz.is_empty() || tz.eq_ignore_ascii_case("UTC") {
            return self.next_run_after(after);
        }
        if let Ok(named) = tz.parse::<chrono_tz::Tz>() {
            return self.next_run_after_tz(after, &named);
        }
        if let Some(offset) = parse_fixed_offset(tz) {
            return self.next_run_after_tz(after, &offset);
        }
        tracing::warn!(timezone = %timezone, "Unrecognized schedule timezone; falling back to UTC");
        self.next_run_after(after)
    }

    /// Calculate the next run time from a given time, matching cron fields in
    /// the supplied timezone's wall clock.
    ///
    /// DST is handled by stepping through instants. A schedule whose minute is
    /// `*` or `*/N`, or whose hour is `*`, follows real time: through an hour that
    /// repeats, and over one that is skipped. Any other schedule (e.g.
    /// `30 1 * * *`, `0 */2 * * *`) has fixed times, and each of them runs once,
    /// whatever the clock does: at the first of two occurrences, and right after
    /// the gap when it is skipped (once for all times in the same gap), as in
    /// Vixie cron. A daily job used to miss that day, a yearly one its year.
    ///
    /// Optimized to prevent CPU exhaustion attacks
    /// Previously iterated up to 31M times (1 year in seconds), now uses smarter stepping
    pub fn next_run_after_tz<Z: chrono::TimeZone>(
        &self,
        after: DateTime<Utc>,
        tz: &Z,
    ) -> Option<DateTime<Utc>> {
        use chrono::{Duration, Timelike};

        if !self.has_reachable_date() {
            return None;
        }

        let after_local = after.with_timezone(tz);
        // Wall-clock of the reference instant. During a DST fall-back the same wall
        // clock occurs at two instants; without this guard next_run computed from a
        // fire instant returns the *repeated* wall time one hour later, double-firing
        // the schedule. Requiring the match's wall clock to be strictly after this
        // skips the repeat while leaving every normal (monotonic) case untouched.
        let after_naive = after_local.naive_local();
        // Only fixed-time schedules need the repeat guard. An interval-like
        // schedule (`*/5 * * * *`, `0 * * * *`) is defined by real time, so it
        // must keep firing through the repeated hour; skipping the repeat made
        // it look as if the next match were tomorrow.
        //
        // A step hour with a fixed minute (`0 */2 * * *`) counts as fixed-time:
        // following real time there would fire it twice an hour apart when the
        // repeated hour is one of its hours.
        let interval_like = matches!(self.minute, CronField::Any | CronField::Step { .. })
            || matches!(self.hour, CronField::Any);
        let mut current = after_local.clone() + Duration::seconds(1);
        // Set to start of second
        current = current.clone().with_nanosecond(0).unwrap_or(current);
        if !interval_like {
            if let Some(after_gap) = self.run_after_gap(&after_local, &current, tz) {
                return Some(after_gap);
            }
        }

        // Use smarter iteration with larger steps when possible
        // Max iterations reduced to prevent CPU exhaustion
        // Each iteration now steps by at least 1 second, but can step by minutes/hours
        let max_iterations = 525600; // 1 year in minutes (much smaller than before)
        let mut iterations = 0;

        while iterations < max_iterations {
            if !interval_like {
                let current_naive = current.naive_local();
                if current_naive <= after_naive {
                    // Inside the repeat of a fall-back hour: every wall time up
                    // to the reference wall clock already had its occurrence.
                    // Wall clock advances 1:1 with real time here, so jump
                    // straight past it instead of mistaking the guard for a
                    // date mismatch (which used to skip to the next midnight
                    // and silence the schedule for most of a day).
                    current += (after_naive - current_naive) + Duration::seconds(1);
                    iterations += 1;
                    continue;
                }
            }

            let second = current.second() as u8;
            let minute = current.minute() as u8;
            let hour = current.hour() as u8;

            let date_matches = self.matches_date(current.date_naive());
            if date_matches && self.matches_time(current.time()) {
                return Some(current.with_timezone(&Utc));
            }

            // Smart stepping - skip ahead by the coarsest unit that cannot match yet.
            // This reduces iterations dramatically for typical cron expressions.
            let step = if !date_matches {
                // Nothing before the next local midnight can match: skip the
                // whole day. Sparse schedules (once a year, a weekday-and-date
                // pair) then cost about one iteration per day instead of crawling
                // through every non-matching day minute by minute until the
                // iteration cap.
                Self::until_next_local_midnight(&current, tz)
            } else if !Self::field_matches(&self.minute, minute)
                && !Self::field_matches(&self.hour, hour)
            {
                // Skip to next hour if neither minute nor hour match
                Duration::seconds(3600 - (minute as i64 * 60) - second as i64)
            } else if !Self::field_matches(&self.minute, minute) {
                // Skip to next minute if minute doesn't match
                Duration::seconds(60 - second as i64)
            } else if !Self::field_matches(&self.second, second) {
                // Just step by 1 second if only second doesn't match
                Duration::seconds(1)
            } else {
                // Second and minute match but the hour does not: jump to the next
                // hour boundary rather than crawling minute by minute.
                Duration::seconds(3600 - (minute as i64 * 60) - second as i64)
            };

            let next = current.clone() + step.max(Duration::seconds(1));
            if !interval_like {
                if let Some(after_gap) = self.run_after_gap(&current, &next, tz) {
                    return Some(after_gap);
                }
            }
            current = next;
            iterations += 1;
        }

        // Log warning if we hit iteration limit (potential attack or bad cron)
        tracing::warn!(
            iterations = iterations,
            "next_run_after hit iteration limit - possible invalid cron or far future schedule"
        );

        None
    }

    /// Day-of-month vs day-of-week follow standard (Vixie) cron semantics: when
    /// BOTH fields are restricted, the day matches if EITHER matches (OR); if
    /// either field is unrestricted, they combine with AND (the restricted field
    /// gates, the other is always true). Previously this was an unconditional AND,
    /// so e.g. `0 0 0 15 * 1` fired only on a 15th that is also a Monday instead of
    /// "the 15th OR any Monday". A field starting with `*` is unrestricted, `*/2`
    /// included, so `0 0 */2 * 1` means odd days that are Mondays, as in Vixie cron.
    fn matches_date(&self, date: chrono::NaiveDate) -> bool {
        use chrono::Datelike;

        let weekday = date.weekday().num_days_from_sunday() as u8;
        let dom_match = Self::field_matches(&self.day_of_month, date.day() as u8);
        // Sunday is both 0 and 7 in cron; chrono reports it as 0, so also
        // match a literal 7 in the day-of-week field.
        let dow_match = Self::field_matches(&self.day_of_week, weekday)
            || (weekday == 0 && Self::field_matches(&self.day_of_week, 7));
        let (dom_restricted, dow_restricted) = self.day_fields_restricted();
        let day_matches = if dom_restricted && dow_restricted {
            dom_match || dow_match
        } else {
            dom_match && dow_match
        };
        day_matches && Self::field_matches(&self.month, date.month() as u8)
    }

    fn matches_time(&self, time: chrono::NaiveTime) -> bool {
        use chrono::Timelike;

        Self::field_matches(&self.second, time.second() as u8)
            && Self::field_matches(&self.minute, time.minute() as u8)
            && Self::field_matches(&self.hour, time.hour() as u8)
    }

    /// The first instant after a gap of the local clock between two instants, when
    /// one of the times it skipped is one of this schedule's.
    fn run_after_gap<Z: chrono::TimeZone>(
        &self,
        from: &DateTime<Z>,
        to: &DateTime<Z>,
        tz: &Z,
    ) -> Option<DateTime<Utc>> {
        use chrono::Offset;

        let offset = |at: &DateTime<Z>| i64::from(at.offset().fix().local_minus_utc());
        let before = offset(from);
        if offset(to) <= before {
            return None;
        }
        // The second in which the clock was put forward.
        let (mut old, mut new) = (from.timestamp(), to.timestamp());
        while new - old > 1 {
            let middle = old + (new - old) / 2;
            if offset(&tz.timestamp_opt(middle, 0).single()?) > before {
                new = middle;
            } else {
                old = middle;
            }
        }
        let after_gap = DateTime::from_timestamp(new, 0)?;
        let first_skipped = after_gap.naive_utc() + chrono::Duration::seconds(before);
        let skipped = offset(&after_gap.with_timezone(tz)) - before;
        (0..skipped)
            .map(|second| first_skipped + chrono::Duration::seconds(second))
            .any(|wall| self.matches_date(wall.date()) && self.matches_time(wall.time()))
            .then_some(after_gap)
    }

    /// Real time from `current` to the next local midnight.
    ///
    /// Counting `86400 - seconds_since_midnight` assumes a 24-hour day: on a
    /// 23-hour spring-forward day it overshoots to 01:00 and skips every match
    /// between 00:00 and 00:59 (a `0 0 * * 1-5` schedule missed Monday).
    fn until_next_local_midnight<Z: chrono::TimeZone>(
        current: &DateTime<Z>,
        tz: &Z,
    ) -> chrono::Duration {
        use chrono::Timelike;

        let wall_seconds = current.num_seconds_from_midnight() as i64;
        let assume_24h = chrono::Duration::seconds(86400 - wall_seconds);
        let Some(midnight) = current
            .date_naive()
            .succ_opt()
            .and_then(|day| day.and_hms_opt(0, 0, 0))
        else {
            return assume_24h;
        };
        match tz.from_local_datetime(&midnight).earliest() {
            Some(target) => target.signed_duration_since(current.clone()),
            // Midnight itself is skipped (a zone that springs forward at 00:00):
            // nothing can match before the first valid instant of that day.
            None => assume_24h,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::{Datelike, TimeZone, Timelike};

    #[test]
    fn test_parse_every_minute() {
        let schedule = CronSchedule::parse("0 * * * * *").unwrap();
        assert!(matches!(schedule.second, CronField::Value(0)));
        assert!(matches!(schedule.minute, CronField::Any));
    }

    #[test]
    fn test_parse_every_5_minutes() {
        let schedule = CronSchedule::parse("0 */5 * * * *").unwrap();
        assert!(matches!(
            schedule.minute,
            CronField::Step { step: 5, min: 0 }
        ));
    }

    #[test]
    fn test_parse_range() {
        let schedule = CronSchedule::parse("0 0 9-17 * * *").unwrap();
        assert!(matches!(schedule.hour, CronField::Range(9, 17)));
    }

    #[test]
    fn test_parse_list() {
        let schedule = CronSchedule::parse("0 0 0 * * 1,3,5").unwrap();
        match schedule.day_of_week {
            CronField::List(days) => {
                assert_eq!(days, vec![1, 3, 5]);
            }
            _ => panic!("Expected list"),
        }
    }

    #[test]
    fn test_invalid_cron_expression() {
        assert!(CronSchedule::parse("* * *").is_err());
        assert!(CronSchedule::parse("0 60 * * * *").is_err());
        assert!(CronSchedule::parse("0 * 25 * * *").is_err());
    }

    #[test]
    fn test_next_run_every_minute() {
        let schedule = CronSchedule::parse("0 * * * * *").unwrap();
        let now = Utc.with_ymd_and_hms(2024, 1, 1, 12, 30, 45).unwrap();
        let next = schedule.next_run_after(now).unwrap();

        assert_eq!(next.minute(), 31);
        assert_eq!(next.second(), 0);
    }

    #[test]
    fn test_next_run_every_5_minutes() {
        let schedule = CronSchedule::parse("0 */5 * * * *").unwrap();
        let now = Utc.with_ymd_and_hms(2024, 1, 1, 12, 3, 0).unwrap();
        let next = schedule.next_run_after(now).unwrap();

        assert_eq!(next.minute(), 5);
        assert_eq!(next.second(), 0);
    }

    #[test]
    fn test_next_run_in_timezone_est() {
        // Noon in New York during EST (winter, UTC-5) is 17:00 UTC.
        let schedule = CronSchedule::parse("0 0 12 * * *").unwrap();
        let now = Utc.with_ymd_and_hms(2026, 1, 15, 0, 0, 0).unwrap();
        let next = schedule
            .next_run_after_in_timezone(now, "America/New_York")
            .unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 1, 15, 17, 0, 0).unwrap());
    }

    #[test]
    fn test_next_run_in_timezone_edt() {
        // Noon in New York during EDT (summer, UTC-4) is 16:00 UTC.
        let schedule = CronSchedule::parse("0 0 12 * * *").unwrap();
        let now = Utc.with_ymd_and_hms(2026, 7, 15, 0, 0, 0).unwrap();
        let next = schedule
            .next_run_after_in_timezone(now, "America/New_York")
            .unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 7, 15, 16, 0, 0).unwrap());
    }

    #[test]
    fn test_next_run_shifts_across_dst_transition() {
        // US DST starts 2026-03-08 02:00 local: the 17:00 UTC fire on the 7th
        // becomes 16:00 UTC from the 8th onward.
        let schedule = CronSchedule::parse("0 0 12 * * *").unwrap();
        let before = Utc.with_ymd_and_hms(2026, 3, 7, 0, 0, 0).unwrap();
        let first = schedule
            .next_run_after_in_timezone(before, "America/New_York")
            .unwrap();
        assert_eq!(first, Utc.with_ymd_and_hms(2026, 3, 7, 17, 0, 0).unwrap());

        let second = schedule
            .next_run_after_in_timezone(first, "America/New_York")
            .unwrap();
        assert_eq!(second, Utc.with_ymd_and_hms(2026, 3, 8, 16, 0, 0).unwrap());
    }

    #[test]
    fn test_next_run_in_fixed_offset_timezone() {
        // 09:00 at +05:30 (no DST) is 03:30 UTC.
        let schedule = CronSchedule::parse("0 0 9 * * *").unwrap();
        let now = Utc.with_ymd_and_hms(2026, 1, 15, 0, 0, 0).unwrap();
        let next = schedule.next_run_after_in_timezone(now, "+05:30").unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 1, 15, 3, 30, 0).unwrap());
    }

    #[test]
    fn test_next_run_unknown_timezone_falls_back_to_utc() {
        let schedule = CronSchedule::parse("0 0 12 * * *").unwrap();
        let now = Utc.with_ymd_and_hms(2026, 1, 15, 0, 0, 0).unwrap();
        let next = schedule
            .next_run_after_in_timezone(now, "Not/A_Zone")
            .unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 1, 15, 12, 0, 0).unwrap());
    }

    #[test]
    fn test_parse_accepts_5_field_cron() {
        // Standard 5-field cron (min hour dom mon dow) — seconds default to 0.
        let five = CronSchedule::parse("0 9 * * *").unwrap();
        let six = CronSchedule::parse("0 0 9 * * *").unwrap();
        let now = Utc.with_ymd_and_hms(2026, 7, 8, 0, 0, 0).unwrap();
        assert_eq!(five.next_run_after(now), six.next_run_after(now));
        assert_eq!(
            five.next_run_after(now),
            Some(Utc.with_ymd_and_hms(2026, 7, 8, 9, 0, 0).unwrap())
        );
        // Other field counts are still rejected.
        assert!(CronSchedule::parse("0 9 * *").is_err());
        assert!(CronSchedule::parse("0 0 0 9 * * *").is_err());
    }

    #[test]
    fn test_cron_dom_dow_or_semantics() {
        // Standard cron: when BOTH day-of-month and day-of-week are restricted,
        // the schedule fires when EITHER matches (OR). "0 0 0 15 * 1" = midnight
        // on the 15th OR any Monday. From Thu 2026-07-09, next Monday is 07-13
        // (before the 15th), so next_run = 2026-07-13.
        let s = CronSchedule::parse("0 0 0 15 * 1").unwrap();
        let now = Utc.with_ymd_and_hms(2026, 7, 9, 0, 0, 0).unwrap();
        assert_eq!(
            s.next_run_after(now),
            Some(Utc.with_ymd_and_hms(2026, 7, 13, 0, 0, 0).unwrap())
        );
        // Only day-of-month restricted (dow = *) -> AND semantics: just the 15th.
        let dom_only = CronSchedule::parse("0 0 0 15 * *").unwrap();
        assert_eq!(
            dom_only.next_run_after(now),
            Some(Utc.with_ymd_and_hms(2026, 7, 15, 0, 0, 0).unwrap())
        );
        // Only day-of-week restricted (dom = *): next Monday.
        let dow_only = CronSchedule::parse("0 0 0 * * 1").unwrap();
        assert_eq!(
            dow_only.next_run_after(now),
            Some(Utc.with_ymd_and_hms(2026, 7, 13, 0, 0, 0).unwrap())
        );
    }

    #[test]
    fn test_create_schedule_request_validation() {
        let valid = CreateScheduleRequest {
            name: "Daily Report".to_string(),
            description: Some("Generate daily report".to_string()),
            cron_expression: "0 0 0 * * *".to_string(),
            timezone: Some("UTC".to_string()),
            queue_name: "reports".to_string(),
            payload_template: serde_json::json!({"type": "daily"}),
            priority: Some(0),
            max_retries: Some(3),
            timeout_seconds: Some(300),
            tags: None,
            metadata: None,
        };
        assert!(valid.validate().is_ok());

        let invalid_name = CreateScheduleRequest {
            name: "".to_string(),
            description: None,
            cron_expression: "0 0 0 * * *".to_string(),
            timezone: None,
            queue_name: "reports".to_string(),
            payload_template: serde_json::json!({}),
            priority: None,
            max_retries: None,
            timeout_seconds: None,
            tags: None,
            metadata: None,
        };
        assert!(invalid_name.validate().is_err());
    }

    #[test]
    fn test_cron_field_matches() {
        assert!(CronSchedule::field_matches(&CronField::Any, 5));
        assert!(CronSchedule::field_matches(&CronField::Value(5), 5));
        assert!(!CronSchedule::field_matches(&CronField::Value(5), 6));
        assert!(CronSchedule::field_matches(&CronField::Range(3, 7), 5));
        assert!(!CronSchedule::field_matches(&CronField::Range(3, 7), 2));
        assert!(CronSchedule::field_matches(
            &CronField::Step { step: 5, min: 0 },
            10
        ));
        assert!(!CronSchedule::field_matches(
            &CronField::Step { step: 5, min: 0 },
            11
        ));
        // Day-of-month/month are 1-based: `*/2` dom = 1,3,5,... and `*/3` month = 1,4,7,10.
        let dom = CronSchedule::parse("0 0 0 */2 * *").unwrap().day_of_month;
        assert!(CronSchedule::field_matches(&dom, 1));
        assert!(!CronSchedule::field_matches(&dom, 2));
        assert!(CronSchedule::field_matches(&dom, 3));
        let mon = CronSchedule::parse("0 0 0 1 */3 *").unwrap().month;
        assert!(CronSchedule::field_matches(&mon, 1));
        assert!(CronSchedule::field_matches(&mon, 4));
        assert!(!CronSchedule::field_matches(&mon, 3));
        assert!(CronSchedule::field_matches(&mon, 10));
        assert!(CronSchedule::field_matches(
            &CronField::List(vec![1, 3, 5]),
            3
        ));
        assert!(!CronSchedule::field_matches(
            &CronField::List(vec![1, 3, 5]),
            2
        ));
    }

    #[test]
    fn test_next_run_no_double_fire_on_dst_fall_back() {
        // US DST ends 2026-11-01: 02:00 EDT -> 01:00 EST, so 01:30 local occurs
        // twice (05:30 UTC in EDT, 06:30 UTC in EST). A 01:30 daily schedule must
        // fire ONCE on Nov 1, not twice.
        let schedule = CronSchedule::parse("0 30 1 * * *").unwrap();
        let start = Utc.with_ymd_and_hms(2026, 10, 31, 12, 0, 0).unwrap();
        let first = schedule
            .next_run_after_in_timezone(start, "America/New_York")
            .unwrap();
        assert_eq!(first, Utc.with_ymd_and_hms(2026, 11, 1, 5, 30, 0).unwrap());
        let second = schedule
            .next_run_after_in_timezone(first, "America/New_York")
            .unwrap();
        // The repeated 06:30 UTC occurrence is skipped; next fire is the following day.
        assert_eq!(second, Utc.with_ymd_and_hms(2026, 11, 2, 6, 30, 0).unwrap());
    }

    #[test]
    fn test_a_run_in_the_spring_forward_gap_comes_right_after_it() {
        // US DST starts 2026-03-08 02:00 local: clocks jump 02:00 -> 03:00, so
        // 02:30 never exists that day. The run of that day comes at 03:00 EDT
        // (07:00 UTC), and the next one at 02:30 EDT again.
        let schedule = CronSchedule::parse("0 30 2 * * *").unwrap();
        let start = Utc.with_ymd_and_hms(2026, 3, 7, 0, 0, 0).unwrap();
        let first = schedule
            .next_run_after_in_timezone(start, "America/New_York")
            .unwrap();
        assert_eq!(first, Utc.with_ymd_and_hms(2026, 3, 7, 7, 30, 0).unwrap());
        let second = schedule
            .next_run_after_in_timezone(first, "America/New_York")
            .unwrap();
        assert_eq!(second, Utc.with_ymd_and_hms(2026, 3, 8, 7, 0, 0).unwrap());
        let third = schedule
            .next_run_after_in_timezone(second, "America/New_York")
            .unwrap();
        assert_eq!(third, Utc.with_ymd_and_hms(2026, 3, 9, 6, 30, 0).unwrap());

        // Once a year, at a time that does not exist in 2027.
        let yearly = CronSchedule::parse("30 2 14 3 *").unwrap();
        let april = Utc.with_ymd_and_hms(2026, 4, 1, 0, 0, 0).unwrap();
        let next = yearly
            .next_run_after_in_timezone(april, "America/New_York")
            .unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2027, 3, 14, 7, 0, 0).unwrap());
        // From the last second before the gap too.
        let eve = next - chrono::Duration::seconds(1);
        assert_eq!(
            yearly.next_run_after_in_timezone(eve, "America/New_York"),
            Some(next)
        );

        // Every five minutes is real time: nothing is made up for.
        let steady = CronSchedule::parse("*/5 * * * *").unwrap();
        assert_eq!(
            steady.next_run_after_in_timezone(next, "America/New_York"),
            Some(next + chrono::Duration::minutes(5))
        );
    }

    /// Two years of runs against a plain definition: each wall time that matches
    /// gives the first instant that shows it, or the first one after the gap.
    #[test]
    fn fixed_times_run_once_whatever_the_clock_does() {
        use chrono::offset::LocalResult;
        use std::collections::BTreeSet;

        // Gaps at 1, 2 and 3 o'clock, at midnight, and one of half an hour.
        let zones = [
            "UTC",
            "America/New_York",
            "Europe/Berlin",
            "Europe/London",
            "Europe/Kyiv",
            "Australia/Lord_Howe",
            "America/Santiago",
            "America/Havana",
            "Africa/Cairo",
            "Asia/Beirut",
        ];
        let expressions = [
            "30 2 * * *",
            "0,30 2 * * *",
            "15 2,3 * * *",
            "0 2-5 * * *",
            "0 */2 * * *",
            "30 1 * * *",
            "0 0 * * *",
            "45 0 * * 0",
            "0 3 * * 0",
            "59 23 * * 6",
            "10 2 1-15 3,4,9,10 *",
            "5 0 1 * *",
        ];
        let start = Utc.with_ymd_and_hms(2026, 1, 2, 0, 0, 0).unwrap();
        let end = Utc.with_ymd_and_hms(2028, 1, 1, 0, 0, 0).unwrap();
        for zone in zones {
            let tz: chrono_tz::Tz = zone.parse().unwrap();
            for expression in expressions {
                let cron = CronSchedule::parse(expression).unwrap();
                let mut expected = BTreeSet::new();
                let mut wall = start.naive_utc() - chrono::Duration::days(2);
                while wall < end.naive_utc() + chrono::Duration::days(2) {
                    if cron.matches_date(wall.date()) && cron.matches_time(wall.time()) {
                        let mut shown = wall;
                        let at = loop {
                            match tz.from_local_datetime(&shown) {
                                LocalResult::Single(at) | LocalResult::Ambiguous(at, _) => {
                                    break at.with_timezone(&Utc)
                                }
                                LocalResult::None => shown += chrono::Duration::minutes(1),
                            }
                        };
                        if at > start && at < end {
                            expected.insert(at);
                        }
                    }
                    wall += chrono::Duration::minutes(1);
                }
                let mut runs = BTreeSet::new();
                let mut at = start;
                while let Some(next) = cron.next_run_after_tz(at, &tz) {
                    if next >= end {
                        break;
                    }
                    runs.insert(next);
                    at = next;
                }
                assert_eq!(runs, expected, "{expression} in {zone}");
            }
        }
    }

    #[test]
    fn test_next_run_europe_kyiv_eet_eest() {
        // IANA Europe/Kyiv still observes DST in 2026 (EET UTC+2 winter /
        // EEST UTC+3 summer). Parliament voted to abolish DST but the law was
        // not signed — tzdb keeps the transitions. 12:00 local → 10:00Z Jan,
        // 09:00Z Jul.
        let schedule = CronSchedule::parse("0 0 12 * * *").unwrap();
        let winter = Utc.with_ymd_and_hms(2026, 1, 15, 0, 0, 0).unwrap();
        let summer = Utc.with_ymd_and_hms(2026, 7, 15, 0, 0, 0).unwrap();
        assert_eq!(
            schedule
                .next_run_after_in_timezone(winter, "Europe/Kyiv")
                .unwrap(),
            Utc.with_ymd_and_hms(2026, 1, 15, 10, 0, 0).unwrap()
        );
        assert_eq!(
            schedule
                .next_run_after_in_timezone(summer, "Europe/Kyiv")
                .unwrap(),
            Utc.with_ymd_and_hms(2026, 7, 15, 9, 0, 0).unwrap()
        );
    }

    #[test]
    fn test_next_run_europe_kyiv_no_double_fire_on_dst_fall_back() {
        // Kyiv DST ends 2026-10-25 04:00 EEST -> 03:00 EET. 03:30 local occurs
        // twice; daily 03:30 must fire once.
        let schedule = CronSchedule::parse("0 30 3 * * *").unwrap();
        let start = Utc.with_ymd_and_hms(2026, 10, 24, 12, 0, 0).unwrap();
        let first = schedule
            .next_run_after_in_timezone(start, "Europe/Kyiv")
            .unwrap();
        // 03:30 EEST on Oct 25 = 00:30 UTC
        assert_eq!(first, Utc.with_ymd_and_hms(2026, 10, 25, 0, 30, 0).unwrap());
        let second = schedule
            .next_run_after_in_timezone(first, "Europe/Kyiv")
            .unwrap();
        // Skip repeated 01:30 UTC; next is Oct 26 03:30 EET = 01:30 UTC
        assert_eq!(
            second,
            Utc.with_ymd_and_hms(2026, 10, 26, 1, 30, 0).unwrap()
        );
    }

    #[test]
    fn test_interval_schedule_keeps_firing_through_kyiv_fall_back() {
        // Kyiv DST ends 2026-10-25 04:00 EEST -> 03:00 EET. An every-5-minutes
        // schedule must keep its real-time cadence through the repeated hour.
        // It used to jump from 03:55 EEST to Monday 00:00, ~21 h of silence.
        let schedule = CronSchedule::parse("0 */5 * * * *").unwrap();
        let fired = Utc.with_ymd_and_hms(2026, 10, 25, 0, 55, 0).unwrap(); // 03:55 EEST
        let next = schedule
            .next_run_after_in_timezone(fired, "Europe/Kyiv")
            .unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 10, 25, 1, 0, 0).unwrap()); // 03:00 EET
        let after = schedule
            .next_run_after_in_timezone(next, "Europe/Kyiv")
            .unwrap();
        assert_eq!(after, Utc.with_ymd_and_hms(2026, 10, 25, 1, 5, 0).unwrap());
    }

    #[test]
    fn test_hourly_schedule_keeps_firing_through_new_york_fall_back() {
        // US DST ends 2026-11-01 02:00 EDT -> 01:00 EST.
        let schedule = CronSchedule::parse("0 0 * * * *").unwrap();
        let mut fired = Utc.with_ymd_and_hms(2026, 11, 1, 4, 0, 0).unwrap(); // 00:00 EDT
        for expected_hour in [5, 6, 7, 8] {
            fired = schedule
                .next_run_after_in_timezone(fired, "America/New_York")
                .unwrap();
            assert_eq!(
                fired,
                Utc.with_ymd_and_hms(2026, 11, 1, expected_hour, 0, 0)
                    .unwrap()
            );
        }
    }

    #[test]
    fn test_fixed_time_schedule_still_fires_once_in_repeated_hour() {
        // Minute and hour both restricted: the repeated 01:15 EST is skipped.
        let fixed = CronSchedule::parse("0 15 1 * * *").unwrap();
        let first = Utc.with_ymd_and_hms(2026, 11, 1, 5, 15, 0).unwrap(); // 01:15 EDT
        assert_eq!(
            fixed
                .next_run_after_in_timezone(first, "America/New_York")
                .unwrap(),
            Utc.with_ymd_and_hms(2026, 11, 2, 6, 15, 0).unwrap()
        );
    }

    #[test]
    fn test_every_two_hours_fires_once_in_berlin_repeated_hour() {
        // Berlin falls back 2026-10-25 03:00 CEST -> 02:00 CET, so 02:00 local
        // happens twice (00:00Z and 01:00Z). `0 */2 * * *` must not fire at both.
        let schedule = CronSchedule::parse("0 0 */2 * * *").unwrap();
        let fired = Utc.with_ymd_and_hms(2026, 10, 25, 0, 0, 0).unwrap(); // 02:00 CEST
        let next = schedule
            .next_run_after_in_timezone(fired, "Europe/Berlin")
            .unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 10, 25, 3, 0, 0).unwrap()); // 04:00 CET
    }

    #[test]
    fn test_midnight_weekday_schedule_survives_spring_forward_day() {
        // Berlin DST starts Sunday 2026-03-29 (23-hour day). A weekday 00:00
        // schedule must fire on Monday 00:00 CEST (Sunday 22:00 UTC); counting
        // a 24-hour day used to land on Monday 01:00 and skip to Tuesday.
        let schedule = CronSchedule::parse("0 0 0 * * 1-5").unwrap();
        let friday = Utc.with_ymd_and_hms(2026, 3, 26, 23, 0, 0).unwrap(); // Fri 00:00 CET
        let next = schedule
            .next_run_after_in_timezone(friday, "Europe/Berlin")
            .unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 3, 29, 22, 0, 0).unwrap());
    }

    #[test]
    fn test_early_morning_monday_schedule_survives_kyiv_spring_forward() {
        // Kyiv DST starts Sunday 2026-03-29 03:00 -> 04:00. Monday 00:30 local
        // is 2026-03-29 21:30 UTC.
        let schedule = CronSchedule::parse("0 30 0 * * 1").unwrap();
        let previous = Utc.with_ymd_and_hms(2026, 3, 22, 22, 30, 0).unwrap(); // Mon 23rd 00:30 EET
        let next = schedule
            .next_run_after_in_timezone(previous, "Europe/Kyiv")
            .unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2026, 3, 29, 21, 30, 0).unwrap());
    }

    #[test]
    fn test_next_run_sparse_yearly_schedule_resolves() {
        // Once-a-year schedule must resolve without exhausting the iteration cap.
        let schedule = CronSchedule::parse("0 0 0 1 1 *").unwrap(); // Jan 1 00:00
        let start = Utc.with_ymd_and_hms(2026, 3, 15, 0, 0, 0).unwrap();
        let next = schedule.next_run_after(start).unwrap();
        assert_eq!(next, Utc.with_ymd_and_hms(2027, 1, 1, 0, 0, 0).unwrap());
    }

    #[test]
    fn test_impossible_calendar_dates_are_rejected_at_parse() {
        // BEFLOW-08: Feb 30 / Apr 31 used to parse, store next_run_at = NULL and
        // never fire, after burning the full iteration cap on the request thread.
        for expr in [
            "0 0 0 30 2 *",
            "0 0 31 4 *",
            "0 0 31 2,4,6,9,11 *",
            "0 0 30-31 2 *",
            "0 0 31 4 */2", // `*/2` day-of-week is unrestricted: AND, so still Apr 31
        ] {
            let err = CronSchedule::parse(expr).expect_err(expr);
            assert!(err.contains("never"), "{expr}: {err}");
        }
        // Reachable: leap day, a 31st in some listed month, and Feb 30 OR Mondays.
        for expr in ["0 0 29 2 *", "0 0 31 2,3 *", "0 0 30 2 1", "0 0 */2 2 *"] {
            assert!(CronSchedule::parse(expr).is_ok(), "{expr}");
        }
    }

    #[test]
    fn test_unreachable_date_short_circuits_next_run() {
        // A schedule built without parse() still answers None, not a year-long scan.
        let schedule = CronSchedule {
            second: CronField::Value(0),
            minute: CronField::Value(0),
            hour: CronField::Value(0),
            day_of_month: CronField::Value(31),
            month: CronField::Value(4),
            day_of_week: CronField::Any,
        };
        assert!(!schedule.has_reachable_date());
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 0, 0, 0).unwrap();
        assert_eq!(schedule.next_run_after(now), None);
    }

    #[test]
    fn test_step_day_field_counts_as_unrestricted() {
        // BEFLOW-30: Vixie cron treats a day field starting with `*` (so `*/N`
        // too) as unrestricted, which makes day-of-month and day-of-week AND.
        // From Thursday 2026-07-09. Odd days AND Mondays: Sat 07-11 is odd but
        // not a Monday; Mon 07-13 is both.
        let now = Utc.with_ymd_and_hms(2026, 7, 9, 0, 0, 0).unwrap();
        let odd_mondays = CronSchedule::parse("0 0 */2 * 1").unwrap();
        assert_eq!(
            odd_mondays.next_run_after(now),
            Some(Utc.with_ymd_and_hms(2026, 7, 13, 0, 0, 0).unwrap())
        );
        // The 1st AND Sun/Tue/Thu/Sat: Aug 1 2026 is a Saturday.
        let first_on_even_weekday = CronSchedule::parse("0 0 1 * */2").unwrap();
        assert_eq!(
            first_on_even_weekday.next_run_after(now),
            Some(Utc.with_ymd_and_hms(2026, 8, 1, 0, 0, 0).unwrap())
        );
    }

    #[test]
    fn test_sparse_leap_day_weekday_schedule_resolves() {
        // Feb 29 that is also a Sunday (`*/7` = Sunday, ANDed) recurs only every
        // 28 years. Stepping minute by minute through every non-matching day ran
        // out of iterations long before reaching it; non-matching days are now
        // skipped whole.
        let schedule = CronSchedule::parse("59 59 23 29 2 */7").unwrap();
        let start = Utc.with_ymd_and_hms(2033, 1, 1, 0, 0, 0).unwrap();
        let next = schedule.next_run_after(start).expect("resolves");
        assert_eq!(next, Utc.with_ymd_and_hms(2060, 2, 29, 23, 59, 59).unwrap());
        assert_eq!(next.weekday(), chrono::Weekday::Sun);
    }

    #[test]
    fn test_validate_timezone_accepts_full_iana_and_offsets() {
        // Previously-listed zones still pass.
        assert!(validate_timezone("UTC").is_ok());
        assert!(validate_timezone("America/New_York").is_ok());
        // Valid IANA zones that the old hardcoded list rejected but the scheduler supports.
        assert!(validate_timezone("Europe/Kyiv").is_ok());
        assert!(validate_timezone("America/Argentina/Buenos_Aires").is_ok());
        assert!(validate_timezone("Etc/GMT+5").is_ok());
        // Fixed offsets.
        assert!(validate_timezone("+05:30").is_ok());
        assert!(validate_timezone("-08:00").is_ok());
        // Still rejects nonsense.
        assert!(validate_timezone("Not/A_Zone").is_err());
        assert!(validate_timezone("+99:99").is_err());
    }
}
