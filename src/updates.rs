//! Image updates: compare running images with their registry, and name the tags that keep
//! the previous image of a service for a rollback.

use serde::Serialize;

/// Update state of one container's image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// The running image is the registry's current one.
    UpToDate,
    /// The registry has a newer image.
    UpdateAvailable,
    /// A newer image is already pulled; the container still runs the old one.
    UpdatePulled,
    /// The image has no registry digest (built or loaded locally).
    LocalImage,
    /// The compose file pins a digest (image@sha256:…): never updated.
    Pinned,
    /// The registry could not be asked (see the error).
    Unknown,
}

/// Image references that cannot move: pinned by digest, or a bare image ID.
pub fn is_pinned(image_ref: &str) -> bool {
    image_ref.contains('@') || image_ref.starts_with("sha256:")
}

/// Is `digest` one of the `repo@sha256:…` entries of an image?
pub fn has_digest(repo_digests: &[String], digest: &str) -> bool {
    repo_digests
        .iter()
        .any(|d| d.rsplit_once('@').is_some_and(|(_, dg)| dg == digest))
}

/// Compares the registry's digest with the running image and the locally tagged one.
pub fn classify(running_digests: &[String], tagged_digests: &[String], remote: &str) -> Status {
    if has_digest(running_digests, remote) {
        Status::UpToDate
    } else if has_digest(tagged_digests, remote) {
        Status::UpdatePulled
    } else if running_digests.is_empty() {
        Status::LocalImage
    } else {
        Status::UpdateAvailable
    }
}

/// Tag that keeps the previous image of a service after compose_update, in the same
/// repository as the service's image, e.g. `nginx:compose-mcp-prev-web-proxy`.
pub fn prev_tag(project: &str, service: &str) -> String {
    let raw = format!("compose-mcp-prev-{project}-{service}");
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '.' || c == '-' {
                c
            } else {
                '_'
            }
        })
        .take(128)
        .collect()
}

/// Short, actionable text for a failed registry lookup; `logged_in`: with credentials.
pub fn registry_error(e: &str, logged_in: bool) -> String {
    let lower = e.to_ascii_lowercase();
    if lower.contains("toomanyrequests") || lower.contains("rate limit") {
        "Registry rate limit reached (Docker Hub limits pulls, and each check \
         counts as one). Try again later."
            .into()
    } else if lower.contains("403") && lower.contains("forbidden by administrative rules") {
        "The socket proxy blocks registry lookups: set DISTRIBUTION: 1.".into()
    } else if lower.contains("unauthorized")
        || lower.contains("denied")
        || lower.contains("authentication required")
        || lower.contains("no basic auth credentials")
    {
        if logged_in {
            "The registry rejected the stored login: token expired, or no read access to this \
             image. The user has to run `docker login` again (README: Private images)."
        } else {
            "The image does not exist or is private, and compose-mcp has no login for this \
             registry (README: Private images)."
        }
        .into()
    } else {
        e.lines()
            .next()
            .unwrap_or_default()
            .chars()
            .take(200)
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: &str = "sha256:aaaa";
    const B: &str = "sha256:bbbb";

    #[test]
    fn pinned() {
        assert!(is_pinned("nginx@sha256:abc"));
        assert!(is_pinned("sha256:abc"));
        assert!(!is_pinned("nginx:alpine"));
        assert!(!is_pinned("registry.local:5000/app"));
    }

    #[test]
    fn states() {
        let running = vec![format!("nginx@{A}")];
        let newer = vec![format!("docker.io/library/nginx@{B}")];
        assert_eq!(classify(&running, &running, A), Status::UpToDate);
        assert_eq!(classify(&running, &newer, B), Status::UpdatePulled);
        assert_eq!(classify(&running, &running, B), Status::UpdateAvailable);
        assert_eq!(classify(&[], &[], B), Status::LocalImage);
    }

    #[test]
    fn tags() {
        assert_eq!(
            prev_tag("media", "jelly fin"),
            "compose-mcp-prev-media-jelly_fin"
        );
        assert_eq!(prev_tag(&"p".repeat(100), &"s".repeat(100)).len(), 128);
    }

    #[test]
    fn errors() {
        assert!(registry_error("toomanyrequests: You have reached", false).contains("rate limit"));
        let denied = "unauthorized: authentication required";
        assert!(registry_error(denied, false).contains("no login"));
        assert!(registry_error(denied, true).contains("rejected"));
        assert!(registry_error("Head: no basic auth credentials", false).contains("no login"));
        assert!(
            registry_error(
                "status code 403: Request forbidden by administrative rules",
                true
            )
            .contains("DISTRIBUTION")
        );
        assert_eq!(registry_error("boom\nmore", false), "boom");
    }
}
