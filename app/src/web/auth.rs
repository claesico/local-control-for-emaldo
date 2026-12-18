// SPDX-License-Identifier: GPL-3.0-only
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)
//
// Sign-in sessions and what each access level may call. A session only names
// the user; the access level is looked up on every request, so removing or
// demoting someone takes effect at once.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use crate::accounts::Access;

const SESSION_LIFETIME: Duration = Duration::from_secs(30 * 24 * 3600);
pub const COOKIE_NAME: &str = "emaldo_sid=";

struct Session {
    user: String,
    expires: Instant,
}

#[derive(Default)]
pub struct Sessions(Mutex<HashMap<String, Session>>);

impl Sessions {
    pub fn issue(&self, user: &str) -> String {
        let token = crate::util::new_token();
        let session = Session {
            user: user.to_string(),
            expires: Instant::now() + SESSION_LIFETIME,
        };
        self.0.lock().unwrap().insert(token.clone(), session);
        token
    }

    pub fn user_of(&self, token: &str) -> Option<String> {
        let mut sessions = self.0.lock().unwrap();
        let now = Instant::now();
        sessions.retain(|_, s| s.expires > now);
        sessions.get(token).map(|s| s.user.clone())
    }

    pub fn remove(&self, token: &str) {
        self.0.lock().unwrap().remove(token);
    }

    /// Sign `user` out everywhere except in the session `keep`.
    pub fn remove_user(&self, user: &str, keep: Option<&str>) {
        self.0
            .lock()
            .unwrap()
            .retain(|token, s| s.user != user || Some(token.as_str()) == keep);
    }
}

/// The bearer token, or else the session cookie.
pub fn token_of(headers: &HashMap<String, String>) -> Option<String> {
    let bearer = headers
        .get("authorization")
        .map(|a| a.trim_start_matches("Bearer ").to_string())
        .filter(|t| !t.is_empty());
    bearer.or_else(|| {
        headers
            .get("cookie")?
            .split(';')
            .find_map(|part| part.trim().strip_prefix(COOKIE_NAME))
            .filter(|t| !t.is_empty())
            .map(str::to_string)
    })
}

/// A viewer is refused everything not listed, so a new endpoint is admin-only
/// until someone decides otherwise.
pub fn permits(access: Access, method: &str, route: &str) -> bool {
    if access == Access::Admin {
        return true;
    }
    match method {
        "GET" => {
            matches!(
                route,
                "/" | "/index.html"
                    | "/app.js"
                    | "/manifest.webmanifest"
                    | "/manifest.json"
                    | "/sw.js"
                    | "/icon.svg"
                    | "/api/v1/role"
                    | "/api/v1/live"
                    | "/api/v1/config"
                    | "/api/v1/schedule"
                    | "/api/v1/status"
                    | "/api/v1/stream"
                    | "/api/v1/events"
                    | "/api/v1/history"
                    | "/api/v1/history/range"
                    | "/api/v1/history/rollups"
                    | "/api/v1/history/export"
                    | "/api/v1/prices/range"
                    | "/api/v1/planners"
                    | "/api/v1/day"
                    | "/api/v1/hardlimits"
                    | "/api/v1/update"
                    | "/api/v1/hardware"
                    | "/api/v1/hardware/info"
            )
        }
        // `preview` only computes a plan; the rest concern the caller alone.
        "POST" => matches!(
            route,
            "/api/v1/preview" | "/api/v1/login" | "/api/v1/logout" | "/api/v1/password"
        ),
        _ => false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn viewers_cannot_change_anything() {
        for route in [
            "/api/v1/config",
            "/api/v1/schedule",
            "/api/v1/cmd",
            "/api/v1/boost",
            "/api/v1/role",
            "/api/v1/walk",
            "/api/v1/geocode",
            "/api/v1/tariff/dk",
            "/api/v1/setup",
            "/api/v1/users",
            "/api/v1/hardlimits/propose",
            "/api/v1/hardlimits/confirm",
            "/api/v1/update/check",
            "/api/v1/update/token",
            "/api/v1/update/install",
            "/api/v1/something/new",
        ] {
            assert!(!permits(Access::Viewer, "POST", route), "{route}");
            assert!(permits(Access::Admin, "POST", route), "{route}");
        }
        assert!(!permits(Access::Viewer, "GET", "/api/v1/users"));
        assert!(!permits(Access::Viewer, "DELETE", "/api/v1/status"));
    }

    #[test]
    fn viewers_can_look() {
        for route in [
            "/api/v1/status",
            "/api/v1/config",
            "/api/v1/hardware",
            "/api/v1/history",
        ] {
            assert!(permits(Access::Viewer, "GET", route), "{route}");
        }
        assert!(permits(Access::Viewer, "POST", "/api/v1/password"));
    }

    #[test]
    fn token_comes_from_the_header_or_the_cookie() {
        let headers = |k: &str, v: &str| HashMap::from([(k.to_string(), v.to_string())]);
        assert_eq!(
            token_of(&headers("authorization", "Bearer abc")).as_deref(),
            Some("abc")
        );
        assert_eq!(
            token_of(&headers("cookie", "a=1; emaldo_sid=xyz")).as_deref(),
            Some("xyz")
        );
        assert_eq!(token_of(&headers("cookie", "emaldo_sid=")), None);
        assert_eq!(token_of(&HashMap::new()), None);
    }

    #[test]
    fn removing_a_user_can_spare_the_current_session() {
        let sessions = Sessions::default();
        let (here, there, other) = (
            sessions.issue("a"),
            sessions.issue("a"),
            sessions.issue("b"),
        );
        sessions.remove_user("a", Some(&here));
        assert_eq!(sessions.user_of(&here).as_deref(), Some("a"));
        assert_eq!(sessions.user_of(&there), None);
        assert_eq!(sessions.user_of(&other).as_deref(), Some("b"));
    }
}
