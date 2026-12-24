//! Request validation middleware using the validator crate
//!
//! Provides a custom Axum extractor that automatically validates request bodies.

use axum::{
    extract::{FromRequest, Request},
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde::de::DeserializeOwned;
use validator::Validate;

/// A validated JSON request body
///
/// This extractor will parse the request body as JSON and validate it using
/// the validator crate. If validation fails, it returns a 400 Bad Request
/// with detailed error information.
#[derive(Debug, Clone, Copy, Default)]
pub struct ValidatedJson<T>(pub T);

/// Validation error response
#[derive(Debug, serde::Serialize)]
pub struct ValidationErrorResponse {
    pub error: String,
    pub code: String,
    /// Human-readable summary (the first field error), so this body carries the
    /// same `code` + `message` pair as every other error response.
    pub message: String,
    pub details: Vec<ValidationFieldError>,
}

impl ValidationErrorResponse {
    fn new(error: &str, code: &str, details: Vec<ValidationFieldError>) -> Self {
        let message = details
            .first()
            .map(|d| {
                if d.message.contains(&d.field) {
                    d.message.clone()
                } else {
                    format!("{}: {}", d.field, d.message)
                }
            })
            .unwrap_or_else(|| error.to_string());
        Self {
            error: error.to_string(),
            code: code.to_string(),
            message,
            details,
        }
    }
}

/// Individual field validation error
#[derive(Debug, serde::Serialize)]
pub struct ValidationFieldError {
    pub field: String,
    pub message: String,
    pub code: Option<String>,
}

/// Validation rejection type
pub struct ValidationRejection {
    errors: validator::ValidationErrors,
}

impl IntoResponse for ValidationRejection {
    fn into_response(self) -> Response {
        let field_errors: Vec<ValidationFieldError> = self
            .errors
            .field_errors()
            .iter()
            .flat_map(|(field, errors)| {
                errors.iter().map(move |error| ValidationFieldError {
                    field: field.to_string(),
                    message: error
                        .message
                        .as_ref()
                        .map(|m| m.to_string())
                        .unwrap_or_else(|| format!("Validation failed for field '{}'", field)),
                    code: error.code.to_string().into(),
                })
            })
            .collect();

        let response =
            ValidationErrorResponse::new("Validation failed", "VALIDATION_ERROR", field_errors);

        (StatusCode::BAD_REQUEST, Json(response)).into_response()
    }
}

/// Parse a serde_json error message and produce a structured field error.
///
/// `serde_json` body-text from Axum looks like one of:
///   * `Failed to deserialize the JSON body into the target type: missing field `queue_name` at line 1 column 2`
///   * `Failed to deserialize the JSON body into the target type: invalid type: integer `123`, expected a string at line 1 column 18`
///   * `Failed to parse the request body as JSON: EOF while parsing a value at line 1 column 0`
///   * ``Expected request with `Content-Type: application/json` `` (no JSON content type)
///
/// We extract the actionable bit (field name + concise message) so callers can
/// fix their request without guessing. The previous "sanitized" implementation
/// returned `Invalid JSON / Missing required field` for ALL of these, which was
/// both inaccurate (the JSON parsed fine; a *field* was missing) and unhelpful
/// (it never told the caller *which* field).
///
/// `status` is axum's: 413 for a body over the limit, 422 for valid JSON that does
/// not fit the request, 400 for anything that is not JSON. The text alone cannot
/// tell them apart (an unknown variant `geofence` contains "eof").
fn parse_json_error(status: StatusCode, body_text: &str) -> (StatusCode, ValidationErrorResponse) {
    let lower = body_text.to_ascii_lowercase();

    if status == StatusCode::PAYLOAD_TOO_LARGE {
        return (
            status,
            ValidationErrorResponse::new(
                "Payload too large",
                "PAYLOAD_TOO_LARGE",
                vec![ValidationFieldError {
                    field: "body".to_string(),
                    message: "The request body is larger than this route accepts".to_string(),
                    code: Some("body_too_large".to_string()),
                }],
            ),
        );
    }

    // No JSON content type (`text/plain`, none at all). The text already is the
    // message; the generic branch below would cut it after the first ": " and
    // leave only the fragment "application/json`". The status stays 400.
    if lower.contains("`content-type: application/json`") {
        return (
            StatusCode::BAD_REQUEST,
            ValidationErrorResponse::new(
                "Invalid JSON",
                "INVALID_JSON",
                vec![ValidationFieldError {
                    field: "Content-Type".to_string(),
                    message: "Expected request with `Content-Type: application/json`".to_string(),
                    code: Some("invalid_content_type".to_string()),
                }],
            ),
        );
    }

    // missing field `name`
    if let Some(rest) = body_text.split("missing field `").nth(1) {
        if let Some(field) = rest.split('`').next() {
            return (
                StatusCode::UNPROCESSABLE_ENTITY,
                ValidationErrorResponse::new(
                    "Validation failed",
                    "VALIDATION_ERROR",
                    vec![ValidationFieldError {
                        field: field.to_string(),
                        message: format!("Field `{}` is required", field),
                        code: Some("missing_field".to_string()),
                    }],
                ),
            );
        }
    }

    // invalid type: ..., expected ...
    if let Some(rest) = body_text.split("invalid type:").nth(1) {
        // Try to find the field via the last "field `X`" hint, otherwise leave blank.
        let field = body_text
            .rsplit("field `")
            .next()
            .and_then(|s| s.split('`').next())
            .filter(|s| !s.contains(' ') && !s.is_empty())
            .unwrap_or("body")
            .to_string();
        let msg = rest
            .split(" at line")
            .next()
            .unwrap_or(rest)
            .trim()
            .trim_end_matches(',');
        return (
            StatusCode::UNPROCESSABLE_ENTITY,
            ValidationErrorResponse::new(
                "Validation failed",
                "VALIDATION_ERROR",
                vec![ValidationFieldError {
                    field,
                    message: format!("Invalid type: {}", msg),
                    code: Some("invalid_type".to_string()),
                }],
            ),
        );
    }

    // Any other value that does not fit: out of range, an unknown variant, a
    // malformed date.
    if status == StatusCode::UNPROCESSABLE_ENTITY {
        let message = body_text
            .split_once(": ")
            .map_or(body_text, |(_, rest)| rest)
            .split(" at line")
            .next()
            .unwrap_or(body_text)
            .trim();
        return (
            status,
            ValidationErrorResponse::new(
                "Validation failed",
                "VALIDATION_ERROR",
                vec![ValidationFieldError {
                    field: "body".to_string(),
                    message: message.to_string(),
                    code: Some("invalid_value".to_string()),
                }],
            ),
        );
    }

    // Truncated JSON: EOF after some input ("EOF while parsing an object at line 1
    // column 17") is malformed, not empty.
    let eof_at_start = lower.contains("line 1 column 0");
    if lower.contains("eof") && !eof_at_start {
        return (
            StatusCode::BAD_REQUEST,
            ValidationErrorResponse::new(
                "Invalid JSON",
                "INVALID_JSON",
                vec![ValidationFieldError {
                    field: "body".to_string(),
                    message: "Malformed JSON: the body ends before the JSON value is complete"
                        .to_string(),
                    code: Some("invalid_json".to_string()),
                }],
            ),
        );
    }

    // empty / EOF
    if lower.contains("eof") || lower.contains("empty") {
        return (
            StatusCode::BAD_REQUEST,
            ValidationErrorResponse::new(
                "Invalid JSON",
                "INVALID_JSON",
                vec![ValidationFieldError {
                    field: "body".to_string(),
                    message: "Request body is empty".to_string(),
                    code: Some("empty_body".to_string()),
                }],
            ),
        );
    }

    // Generic syntactic JSON error.
    let trimmed = body_text
        .split_once(": ")
        .map(|(_, rest)| rest)
        .unwrap_or(body_text);
    let message = trimmed
        .split(" at line")
        .next()
        .unwrap_or(trimmed)
        .trim()
        .to_string();

    (
        StatusCode::BAD_REQUEST,
        ValidationErrorResponse::new(
            "Invalid JSON",
            "INVALID_JSON",
            vec![ValidationFieldError {
                field: "body".to_string(),
                message: if message.is_empty() {
                    "Malformed JSON".to_string()
                } else {
                    message
                },
                code: Some("invalid_json".to_string()),
            }],
        ),
    )
}

impl<S, T> FromRequest<S> for ValidatedJson<T>
where
    T: DeserializeOwned + Validate,
    S: Send + Sync,
{
    type Rejection = Response;

    async fn from_request(req: Request, state: &S) -> Result<Self, Self::Rejection> {
        let Json(value) = Json::<T>::from_request(req, state).await.map_err(|e| {
            let body_text = e.body_text();
            tracing::debug!(error = %body_text, "JSON parse error");
            let (status, response) = parse_json_error(e.status(), &body_text);
            (status, Json(response)).into_response()
        })?;

        value
            .validate()
            .map_err(|errors| ValidationRejection { errors }.into_response())?;

        Ok(ValidatedJson(value))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_validation_error_serialization() {
        let response = ValidationErrorResponse::new(
            "Validation failed",
            "VALIDATION_ERROR",
            vec![ValidationFieldError {
                field: "name".to_string(),
                message: "Name is required".to_string(),
                code: Some("required".to_string()),
            }],
        );

        let json = serde_json::to_string(&response).unwrap();
        assert!(json.contains("VALIDATION_ERROR"));
        assert!(json.contains("Name is required"));
    }

    #[test]
    fn test_parse_value_that_does_not_fit_is_not_called_malformed_json() {
        let body = "Failed to deserialize the JSON body into the target type: kind: unknown variant `geofence`, expected `a` or `b` at line 1 column 18";
        let (status, resp) = parse_json_error(StatusCode::UNPROCESSABLE_ENTITY, body);
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(resp.code, "VALIDATION_ERROR");
        assert!(resp.message.contains("unknown variant `geofence`"));
        assert!(!resp.message.contains("line 1"));
    }

    #[test]
    fn test_parse_body_over_the_limit() {
        let body = "Failed to buffer the request body: length limit exceeded";
        let (status, resp) = parse_json_error(StatusCode::PAYLOAD_TOO_LARGE, body);
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(resp.code, "PAYLOAD_TOO_LARGE");
    }

    #[test]
    fn test_parse_missing_field() {
        let body = "Failed to deserialize the JSON body into the target type: missing field `queue_name` at line 1 column 2";
        let (status, resp) = parse_json_error(StatusCode::UNPROCESSABLE_ENTITY, body);
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert_eq!(resp.code, "VALIDATION_ERROR");
        assert_eq!(resp.details[0].field, "queue_name");
        assert!(resp.details[0].message.contains("queue_name"));
        assert_eq!(resp.details[0].code.as_deref(), Some("missing_field"));
    }

    #[test]
    fn test_parse_invalid_type() {
        let body = "Failed to deserialize the JSON body into the target type: invalid type: integer `123`, expected a string at line 1 column 18";
        let (status, resp) = parse_json_error(StatusCode::UNPROCESSABLE_ENTITY, body);
        assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY);
        assert!(resp.details[0].message.contains("expected a string"));
        assert_eq!(resp.details[0].code.as_deref(), Some("invalid_type"));
    }

    #[test]
    fn test_parse_truncated_body_is_not_called_empty() {
        let body = "Failed to parse the request body as JSON: EOF while parsing an object at line 1 column 17";
        let (status, resp) = parse_json_error(StatusCode::BAD_REQUEST, body);
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(resp.code, "INVALID_JSON");
        assert!(!resp.details[0].message.to_lowercase().contains("empty"));
        assert!(resp.message.contains("Malformed JSON"));
    }

    #[test]
    fn test_parse_empty_body() {
        let body = "Failed to parse the request body as JSON: EOF while parsing a value at line 1 column 0";
        let (status, resp) = parse_json_error(StatusCode::BAD_REQUEST, body);
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(resp.code, "INVALID_JSON");
        assert!(resp.details[0].message.to_lowercase().contains("empty"));
    }

    #[test]
    fn test_parse_missing_content_type_keeps_the_whole_message() {
        // axum's MissingJsonContentType text, which has a ": " inside the code span.
        let body = "Expected request with `Content-Type: application/json`";
        let (status, resp) = parse_json_error(StatusCode::BAD_REQUEST, body);
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(resp.code, "INVALID_JSON");
        assert_eq!(
            resp.message,
            "Expected request with `Content-Type: application/json`"
        );
        assert_eq!(resp.details[0].field, "Content-Type");
        assert_eq!(resp.details[0].message, resp.message);
    }
}
