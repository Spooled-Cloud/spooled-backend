//! Security Middleware
//!
//! This module provides security-related middleware including:
//! - Security headers (CSP, HSTS, X-Frame-Options, etc.)
//! - Request sanitization
//! - CORS configuration helpers

use axum::{
    body::Body,
    http::{header, HeaderValue, Request},
    middleware::Next,
    response::Response,
};

/// Security headers to add to all responses
pub const SECURITY_HEADERS: &[(&str, &str)] = &[
    // Prevent clickjacking
    ("x-frame-options", "DENY"),
    // Prevent MIME sniffing
    ("x-content-type-options", "nosniff"),
    // XSS protection (for legacy browsers)
    ("x-xss-protection", "1; mode=block"),
    // Referrer policy
    ("referrer-policy", "strict-origin-when-cross-origin"),
    // Content Security Policy for API
    (
        "content-security-policy",
        "default-src 'none'; frame-ancestors 'none'",
    ),
    // Permissions policy
    (
        "permissions-policy",
        "accelerometer=(), camera=(), geolocation=(), microphone=()",
    ),
];

/// Add security headers to response
pub async fn security_headers_middleware(request: Request<Body>, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();

    for (name, value) in SECURITY_HEADERS {
        if let Ok(header_name) = header::HeaderName::from_lowercase(name.as_bytes()) {
            // from_static is infallible for &'static str
            let header_value = HeaderValue::from_static(value);
            headers.insert(header_name, header_value);
        }
    }

    // Add HSTS header in production (when behind HTTPS)
    // Check environment variable to enable HSTS
    if crate::config::env_flag("ENABLE_HSTS", false).unwrap_or(false) {
        headers.insert(
            header::STRICT_TRANSPORT_SECURITY,
            HeaderValue::from_static("max-age=31536000; includeSubDomains; preload"),
        );
    }

    response
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_security_headers_count() {
        assert!(SECURITY_HEADERS.len() >= 5);
    }
}
