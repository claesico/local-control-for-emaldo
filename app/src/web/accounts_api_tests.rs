// SPDX-License-Identifier: GPL-3.0-only
//
// (Ported from Hannes Westman's fork: github.com/klaparp/local-control-for-emaldo.)
//
// Whole requests through the server, so the access gate is tested where it
// sits and not only as a function.

use std::io::{Cursor, Read, Write};
use std::sync::Arc;

use serde_json::{json, Value};

use crate::web::WebServer;

const ADMIN_PW: &str = "admin-password";
const GUEST_PW: &str = "guest-password";

/// A request to read from and a response written back.
struct Exchange {
    request: Cursor<Vec<u8>>,
    response: Vec<u8>,
}

impl Read for Exchange {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.request.read(buf)
    }
}

impl Write for Exchange {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.response.write(buf)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

fn server(tag: &str) -> Arc<WebServer> {
    let dir = std::env::temp_dir().join(format!("lce-web-{tag}-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = crate::config::Store::load(&dir.join("config.json")).unwrap();
    let mut c = cfg.get();
    c.admin.password_salt = crate::util::new_salt();
    c.admin.password_hash = crate::util::hash_password(ADMIN_PW, &c.admin.password_salt);
    cfg.save(&c).unwrap();
    WebServer::new(cfg, crate::telemetry::Store::new(), None)
}

fn send(server: &WebServer, method: &str, path: &str, token: &str, body: Value) -> (u16, Value) {
    let body = if body.is_null() {
        String::new()
    } else {
        body.to_string()
    };
    let request = format!(
        "{method} {path} HTTP/1.1\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    );
    let mut exchange = Exchange {
        request: Cursor::new(request.into_bytes()),
        response: Vec::new(),
    };
    server.serve(&mut exchange, false);
    let response = String::from_utf8_lossy(&exchange.response).into_owned();
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let json = response
        .split_once("\r\n\r\n")
        .map(|(_, b)| b)
        .unwrap_or("");
    (status, serde_json::from_str(json).unwrap_or(Value::Null))
}

fn login(server: &WebServer, user: &str, password: &str) -> String {
    let (status, reply) = send(
        server,
        "POST",
        "/api/v1/login",
        "",
        json!({"user": user, "password": password}),
    );
    assert_eq!(status, 200, "{reply}");
    reply["token"].as_str().unwrap().to_string()
}

fn create_guest(server: &WebServer, admin: &str, access: &str) -> (u16, Value) {
    let request = json!({
        "action": "create", "name": "guest", "access": access,
        "password": GUEST_PW, "admin_password": ADMIN_PW,
    });
    send(server, "POST", "/api/v1/users", admin, request)
}

/// A request without the bearer header, answered with the whole response:
/// for routes where the content type or body is not a session's JSON.
fn send_plain(server: &WebServer, request: String) -> (u16, String, String) {
    let mut exchange = Exchange {
        request: Cursor::new(request.into_bytes()),
        response: Vec::new(),
    };
    server.serve(&mut exchange, false);
    let response = String::from_utf8_lossy(&exchange.response).into_owned();
    let status = response
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    let (head, body) = response.split_once("\r\n\r\n").unwrap_or(("", ""));
    let ctype = head
        .lines()
        .find_map(|l| {
            let (k, v) = l.split_once(':')?;
            k.trim()
                .eq_ignore_ascii_case("content-type")
                .then(|| v.trim().to_string())
        })
        .unwrap_or_default();
    (status, ctype, body.to_string())
}

#[test]
fn a_viewer_can_look_but_not_change() {
    let server = server("viewer");
    let admin = login(&server, "", ADMIN_PW);
    assert_eq!(create_guest(&server, &admin, "viewer").0, 200);
    let guest = login(&server, "Guest", GUEST_PW);

    assert_eq!(
        send(&server, "GET", "/api/v1/status", &guest, Value::Null).0,
        200
    );
    assert_eq!(
        send(&server, "GET", "/api/v1/config", &guest, Value::Null).0,
        200
    );
    let (_, role) = send(&server, "GET", "/api/v1/role", &guest, Value::Null);
    assert_eq!(
        (role["user"].as_str(), role["access"].as_str()),
        (Some("guest"), Some("viewer"))
    );

    let before = server.cfg.get().policy.reserve_percent;
    let change = json!({"policy.reserve_percent": before + 7.0});
    for (path, body) in [
        ("/api/v1/config", change),
        ("/api/v1/schedule", json!({"enable": 0})),
        ("/api/v1/boost", json!({"minutes": 0})),
        ("/api/v1/cmd", json!({"cmd": "walk"})),
        (
            "/api/v1/cmd",
            json!({"cmd": "gridrewards_configure", "args": {"enabled": true}}),
        ),
        ("/api/v1/role", json!({"role": "bridge"})),
        (
            "/api/v1/users",
            json!({"action": "delete", "name": "guest"}),
        ),
        ("/api/v1/update/install", json!({})),
    ] {
        assert_eq!(send(&server, "POST", path, &guest, body).0, 403, "{path}");
    }
    assert_eq!(
        send(&server, "GET", "/api/v1/users", &guest, Value::Null).0,
        403
    );
    assert_eq!(server.cfg.get().policy.reserve_percent, before);
}

#[test]
fn removing_or_demoting_a_user_takes_effect_at_once() {
    let server = server("revoke");
    let admin = login(&server, "admin", ADMIN_PW);
    create_guest(&server, &admin, "admin");
    let guest = login(&server, "guest", GUEST_PW);
    assert_eq!(
        send(&server, "GET", "/api/v1/users", &guest, Value::Null).0,
        200
    );

    let change = |action: &str| json!({"action": action, "name": "guest", "access": "viewer", "admin_password": ADMIN_PW});
    assert_eq!(
        send(
            &server,
            "POST",
            "/api/v1/users",
            &admin,
            change("set_access")
        )
        .0,
        200
    );
    assert_eq!(
        send(&server, "GET", "/api/v1/users", &guest, Value::Null).0,
        403
    );
    assert_eq!(
        send(&server, "POST", "/api/v1/users", &admin, change("delete")).0,
        200
    );
    assert_eq!(
        send(&server, "GET", "/api/v1/status", &guest, Value::Null).0,
        401
    );
}

#[test]
fn account_changes_need_the_password_again_and_spare_the_builtin_admin() {
    let server = server("guard");
    let admin = login(&server, "admin", ADMIN_PW);
    let no_password =
        json!({"action": "create", "name": "x", "access": "viewer", "password": GUEST_PW});
    assert_eq!(
        send(&server, "POST", "/api/v1/users", &admin, no_password).0,
        403
    );
    let delete_admin = json!({"action": "delete", "name": "admin", "admin_password": ADMIN_PW});
    assert_eq!(
        send(&server, "POST", "/api/v1/users", &admin, delete_admin).0,
        400
    );
    assert_eq!(
        send(&server, "GET", "/api/v1/users", "", Value::Null).0,
        401
    );
}

#[test]
fn everyone_changes_their_own_password_only() {
    let server = server("password");
    let admin = login(&server, "admin", ADMIN_PW);
    create_guest(&server, &admin, "viewer");
    let guest = login(&server, "guest", GUEST_PW);
    let change = json!({"current": GUEST_PW, "new": "another-password"});
    assert_eq!(
        send(&server, "POST", "/api/v1/password", &guest, change).0,
        200
    );
    login(&server, "guest", "another-password");
    login(&server, "admin", ADMIN_PW);
}

#[test]
fn the_savings_card_is_computed_only_when_switched_on() {
    let server = server("savings");
    let admin = login(&server, "admin", ADMIN_PW);
    let (_, role) = send(&server, "GET", "/api/v1/role", "", Value::Null);
    assert_eq!(role["show_savings"], json!(false));
    assert_eq!(
        send(&server, "GET", "/api/v1/savings/today", &admin, Value::Null).0,
        404
    );
    let on = json!({"web.show_savings": true});
    assert_eq!(send(&server, "POST", "/api/v1/config", &admin, on).0, 200);
    let (_, role) = send(&server, "GET", "/api/v1/role", "", Value::Null);
    assert_eq!(role["show_savings"], json!(true));
    let (status, reply) = send(&server, "GET", "/api/v1/savings/today", &admin, Value::Null);
    assert_eq!(status, 200, "{reply}");
    assert_eq!(reply["day"]["samples"], json!(0));
    assert_eq!(
        send(&server, "GET", "/api/v1/savings/today", "", Value::Null).0,
        401
    );
}

#[test]
fn role_response_includes_vendor_protection_status() {
    let server = server("vendor-protection");
    // Unauthenticated role probe must not disclose host file/module details.
    let (status, pub_role) = send(&server, "GET", "/api/v1/role", "", Value::Null);
    assert_eq!(status, 200, "{pub_role}");
    assert_eq!(pub_role["role"], json!("driver"));
    assert!(pub_role["vendor_protection"].is_null(), "{pub_role}");

    let admin = login(&server, "", ADMIN_PW);
    let (status, role) = send(&server, "GET", "/api/v1/role", &admin, Value::Null);
    assert_eq!(status, 200, "{role}");
    assert_eq!(role["role"], json!("driver"));
    let vp = &role["vendor_protection"];
    assert!(vp.is_object(), "{vp}");
    for key in [
        "protected",
        "emaldo_apt_source",
        "rootfsd_update_present",
        "vendor_app_present",
        "monitor_units_enabled",
        "mcu_module_on_disk_different",
    ] {
        assert!(vp[key].is_boolean(), "missing boolean {key}: {vp}");
    }
    assert!(
        vp["loaded_mcu_module_version"].is_string() || vp["loaded_mcu_module_version"].is_null()
    );
    assert!(vp["disk_mcu_module_version"].is_string() || vp["disk_mcu_module_version"].is_null());
    assert!(vp["warnings"].is_array(), "{vp}");
}

#[test]
fn grid_rewards_tab_follows_the_single_emaldo_switch() {
    let server = server("grui");
    assert!(!server.cfg.get().vendor_cloud.enabled);
    let (_, role) = send(&server, "GET", "/api/v1/role", "", Value::Null);
    assert_eq!(role["emaldo_enabled"], json!(false));
    {
        let mut c = server.cfg.get();
        c.vendor_cloud.enabled = true;
        server.cfg.save(&c).unwrap();
    }
    server.set_emaldo_enabled(true);
    let (_, role) = send(&server, "GET", "/api/v1/role", "", Value::Null);
    assert_eq!(role["emaldo_enabled"], json!(true));
}

#[test]
fn emaldo_enable_uses_device_token_and_user_login_is_removed() {
    let server = server("emaldo");
    let admin = login(&server, "admin", ADMIN_PW);
    let (_, status) = send(&server, "GET", "/api/v1/emaldo", &admin, Value::Null);
    assert_eq!(status["enabled"], json!(false));

    // Without device identity (no /root/config.toml on a test host and no
    // overrides) enabling is refused cleanly.
    let (code, reply) = send(&server, "POST", "/api/v1/emaldo/enable", &admin, json!({}));
    assert_eq!(code, 400, "{reply}");
    assert!(!server.cfg.get().vendor_cloud.enabled);

    // User-login endpoint is retired and no longer routes.
    let (code, _) = send(
        &server,
        "POST",
        "/api/v1/emaldo/connect",
        &admin,
        json!({"email": "person@example.test", "password": "pw"}),
    );
    assert_eq!(code, 404);

    // With the battery's device identity (normally read from /root/config.toml),
    // enabling works with no user login: cloud leg + metrics on, plan_fetch off.
    {
        let mut c = server.cfg.get();
        c.vendor_cloud.cloud_token = "device-tok".into();
        c.vendor_cloud.home_id = "home-1".into();
        c.vendor_cloud.device_id = "DEV123".into();
        server.cfg.save(&c).unwrap();
    }
    let (code, reply) = send(
        &server,
        "POST",
        "/api/v1/config",
        &admin,
        json!({"vendor_cloud.enabled": true}),
    );
    assert_eq!(code, 200, "{reply}");
    assert!(server.cfg.get().vendor_cloud.enabled);
    // Unticking the Settings checkbox patches vendor_cloud.enabled back off.
    let (code, reply) = send(
        &server,
        "POST",
        "/api/v1/config",
        &admin,
        json!({"vendor_cloud.enabled": false}),
    );
    assert_eq!(code, 200, "{reply}");
    assert!(!server.cfg.get().vendor_cloud.enabled);

    let (code, reply) = send(&server, "POST", "/api/v1/emaldo/disable", &admin, json!({}));
    assert_eq!(code, 200, "{reply}");
    assert!(!server.cfg.get().vendor_cloud.enabled);

    let (code, reply) = send(&server, "POST", "/api/v1/emaldo/enable", &admin, json!({}));
    assert_eq!(code, 200, "{reply}");
    let cfg = server.cfg.get();
    assert!(cfg.vendor_cloud.enabled);
    assert!(!cfg.vendor_cloud.plan_fetch);
    assert!(cfg.vendor_cloud.metrics);
    assert!(
        cfg.vendor_cloud.mqtt_watch,
        "Emaldo switch opens MQTT down/cmd watch"
    );
    // Actuation stays strictly opt-in even with mqtt_watch on.
    assert!(!cfg.vendor_cloud.commands.control);
    assert!(!cfg.gridrewards.allow_fast_fcr);
    let (_, status) = send(&server, "GET", "/api/v1/emaldo", &admin, Value::Null);
    assert_eq!(status["device_ready"], json!(true));

    // Even a leftover UAC token file on disk no longer turns on plan_fetch or login.
    std::fs::write(
        server.cfg.dir().join("vendor_cloud_uac.json"),
        r#"{"refresh_token":"rt","access_token":"","expires_at":0,"email":"person@example.test"}"#,
    )
    .unwrap();
    let (code, reply) = send(&server, "POST", "/api/v1/emaldo/enable", &admin, json!({}));
    assert_eq!(code, 200, "{reply}");
    let cfg = server.cfg.get();
    assert!(cfg.vendor_cloud.enabled);
    assert!(!cfg.vendor_cloud.plan_fetch);
    assert!(cfg.vendor_cloud.metrics);
    assert!(cfg.vendor_cloud.mqtt_watch);
    assert!(!cfg.vendor_cloud.commands.control);
    assert!(!cfg.gridrewards.allow_fast_fcr);

    let (code, reply) = send(&server, "POST", "/api/v1/emaldo/disable", &admin, json!({}));
    assert_eq!(code, 200, "{reply}");
    let cfg = server.cfg.get();
    assert!(!cfg.vendor_cloud.enabled);
}

#[test]
fn changing_the_per_phase_split_asks_for_the_password_again() {
    let server = server("phasebal");
    let admin = login(&server, "admin", ADMIN_PW);
    let before = server.cfg.get().policy.phase_balance.gain;
    // A dotted patch without the password is refused and changes nothing.
    let (status, reply) = send(
        &server,
        "POST",
        "/api/v1/config",
        &admin,
        json!({"policy.phase_balance.gain": 0.6}),
    );
    assert_eq!(status, 403, "{reply}");
    assert_eq!(server.cfg.get().policy.phase_balance.gain, before);
    // With the password it goes through.
    let ok = json!({"policy.phase_balance.gain": 0.6, "password": ADMIN_PW});
    assert_eq!(send(&server, "POST", "/api/v1/config", &admin, ok).0, 200);
    assert_eq!(server.cfg.get().policy.phase_balance.gain, 0.6);
    // A whole document that keeps the split unchanged needs no password.
    let doc = send(&server, "GET", "/api/v1/config", &admin, Value::Null).1;
    assert_eq!(
        send(
            &server,
            "POST",
            "/api/v1/config",
            &admin,
            json!({"config": doc})
        )
        .0,
        200
    );
    // But one that would change the split does (a stale page cannot revert
    // it silently).
    let mut d2 = doc.clone();
    d2["policy"]["phase_balance"]["gain"] = json!(0.3);
    assert_eq!(
        send(
            &server,
            "POST",
            "/api/v1/config",
            &admin,
            json!({"config": d2})
        )
        .0,
        403
    );
    // Unrelated dotted keys still work without a password.
    let other = json!({"policy.reserve_percent": 40.0});
    assert_eq!(
        send(&server, "POST", "/api/v1/config", &admin, other).0,
        200
    );
}

#[test]
fn the_theme_survives_a_config_put_and_reaches_the_role_probe() {
    let server = server("theme");
    let admin = login(&server, "admin", ADMIN_PW);
    let (_, role) = send(&server, "GET", "/api/v1/role", "", Value::Null);
    assert_eq!(role["theme"], json!("system"));
    let light = json!({"web.theme": "light"});
    assert_eq!(
        send(&server, "POST", "/api/v1/config", &admin, light).0,
        200
    );
    let (_, role) = send(&server, "GET", "/api/v1/role", "", Value::Null);
    assert_eq!(role["theme"], json!("light"));
}

#[test]
fn tariff_config_values_are_validated() {
    let server = server("tariff");
    let admin = login(&server, "admin", ADMIN_PW);
    // A realistic share pair goes through and is stored.
    let ok = json!({
        "policy.optimizer.tariff.import_markup_spot_share": 0.05,
        "policy.optimizer.tariff.export_markup_spot_share": -0.02,
    });
    assert_eq!(send(&server, "POST", "/api/v1/config", &admin, ok).0, 200);
    let t = &server.cfg.get().policy.optimizer.tariff;
    assert_eq!(t.import_markup_spot_share, 0.05);
    assert_eq!(t.export_markup_spot_share, -0.02);
    // The bounds themselves are inclusive.
    let edges = json!({
        "policy.optimizer.tariff.import_markup_spot_share": 1.0,
        "policy.optimizer.tariff.export_markup_spot_share": -1.0,
        "policy.optimizer.tariff.vat_rate": 1.0,
    });
    assert_eq!(
        send(&server, "POST", "/api/v1/config", &admin, edges).0,
        200
    );
    // Out of range is refused with a named error, and nothing is changed.
    let before = server.cfg.get().policy.optimizer.tariff.clone();
    for (key, v) in [
        ("import_markup_spot_share", json!(1.5)),
        ("export_markup_spot_share", json!(-1.5)),
        ("hourly_grid_share", json!(150.0)),
        ("vat_rate", json!(2.5)),
        ("vat_rate", json!(-0.1)),
        ("export_fee_eur_kwh", json!(9.0)),
        ("hourly_extra_eur_kwh", json!(-9.0)),
        ("import_markup_spot_share", json!(1e300)),
        ("export_markup_spot_share", json!(1e300)),
        ("import_markup_eur_kwh", json!(1e300)),
        ("export_floor_eur_kwh", json!(-1e300)),
    ] {
        let patch = json!({ &format!("policy.optimizer.tariff.{key}"): v });
        let (status, reply) = send(&server, "POST", "/api/v1/config", &admin, patch);
        assert_eq!(status, 400, "{key} = {v}: {reply}");
        assert!(
            reply["error"]
                .as_str()
                .unwrap_or("")
                .contains("policy.optimizer.tariff"),
            "{reply}"
        );
    }
    // A non-finite entry in the hourly list cannot be written either.
    let hourly = json!({"policy.optimizer.tariff.hourly_grid_eur": [0.05, 1000000.0]});
    let (status, reply) = send(&server, "POST", "/api/v1/config", &admin, hourly);
    assert_eq!(status, 400, "{reply}");
    assert!(reply["error"].as_str().unwrap().contains("hourly_grid_eur"));
    assert_eq!(
        serde_json::to_value(&server.cfg.get().policy.optimizer.tariff).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
    // The whole-document path is guarded the same way (a stale page cannot
    // sneak a broken share past via its full copy).
    let doc = send(&server, "GET", "/api/v1/config", &admin, Value::Null).1;
    let mut bad = doc.clone();
    bad["policy"]["optimizer"]["tariff"]["export_markup_spot_share"] = json!(150.0);
    let (status, reply) = send(
        &server,
        "POST",
        "/api/v1/config",
        &admin,
        json!({"config": bad}),
    );
    assert_eq!(status, 400, "{reply}");
    assert_eq!(
        serde_json::to_value(&server.cfg.get().policy.optimizer.tariff).unwrap(),
        serde_json::to_value(&before).unwrap()
    );
}

#[test]
fn the_grid_owner_list_is_for_admin_sessions_only() {
    // GET /api/v1/tariff/dk/owners reaches Energi Data Service, so it sits
    // behind the default-deny gate: nobody without a session, nobody viewing,
    // only an admin gets past the auth stage. The upstream fetch itself is
    // not made here (fetched, failed or rate limited are all "not refused").
    let server = server("owners");
    let admin = login(&server, "admin", ADMIN_PW);
    create_guest(&server, &admin, "viewer");
    let guest = login(&server, "guest", GUEST_PW);

    assert_eq!(
        send(&server, "GET", "/api/v1/tariff/dk/owners", "", Value::Null).0,
        401
    );
    assert_eq!(
        send(
            &server,
            "GET",
            "/api/v1/tariff/dk/owners",
            &guest,
            Value::Null
        )
        .0,
        403
    );
    let (status, reply) = send(
        &server,
        "GET",
        "/api/v1/tariff/dk/owners",
        &admin,
        Value::Null,
    );
    assert_ne!(status, 401, "{reply}");
    assert_ne!(status, 403, "{reply}");
}

#[test]
fn the_grid_company_list_is_served_without_a_login() {
    // Public regulator data, served like the page's other static files: no
    // session, before or after setup.
    let server = server("grid-companies");
    let request = "GET /grid_companies.json HTTP/1.1\r\n\r\n";
    let (status, ctype, body) = send_plain(&server, request.to_string());
    assert_eq!(status, 200, "{body}");
    assert_eq!(ctype, "application/json");
    let list: Value = serde_json::from_str(&body).expect("grid_companies.json is JSON");
    for country in ["se", "fi"] {
        let companies = list[country]["companies"].as_array().expect(country);
        assert!(!companies.is_empty(), "{country} has no companies");
        let name = companies[0]["name"].as_str().expect(country);
        assert!(!name.trim().is_empty(), "{country} company without a name");
    }
    assert_eq!(
        list["se"]["companies"][0]["name"],
        json!("AB Borlänge Energi Elnät")
    );
    assert_eq!(
        list["fi"]["companies"][0]["name"],
        json!("Alajärven Sähkö Oy")
    );
}

#[test]
fn the_solar_backfill_route_is_gone() {
    // The forecast correction learns continuously; the manual calibration
    // backfill (and its Open-Meteo history fetch) was removed.
    let server = server("backfill");
    let admin = login(&server, "admin", ADMIN_PW);
    let (status, reply) = send(
        &server,
        "POST",
        "/api/v1/solar/backfill",
        &admin,
        json!({"days": 30}),
    );
    assert_eq!(status, 404, "{reply}");
}

#[test]
fn the_settings_pages_serve_the_spa_shell() {
    // The settings area is split into /settings/setup/, /settings/base/,
    // /settings/solar/ and /settings/authentication/; all of them (and their
    // bare forms) serve the SPA shell.
    let srv = server("settings-shell");
    for path in [
        "/settings",
        "/settings/",
        "/settings/setup",
        "/settings/setup/",
        "/settings/base",
        "/settings/base/",
        "/settings/solar",
        "/settings/solar/",
        "/settings/ev-charger",
        "/settings/ev-charger/",
        "/settings/authentication",
        "/settings/authentication/",
    ] {
        let request = format!("GET {path} HTTP/1.1\r\n\r\n");
        let mut ex = Exchange {
            request: Cursor::new(request.into_bytes()),
            response: Vec::new(),
        };
        srv.serve(&mut ex, false);
        let response = String::from_utf8_lossy(&ex.response).into_owned();
        let status = response
            .split_whitespace()
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or(0);
        assert_eq!(status, 200, "{path} status");
        assert!(response.contains("Content-Type: text/html"), "{path} type");
        assert!(
            response.contains("id=\"solar\""),
            "{path}: solar pane missing"
        );
        assert!(
            response.contains("id=\"base\""),
            "{path}: base pane missing"
        );
        assert!(
            response.contains("id=\"authentication\""),
            "{path}: authentication pane missing"
        );
    }
}

#[test]
fn the_shell_script_keeps_the_solar_routing_and_fields() {
    // /app.js must reach the browser with the solar sub-page routing and the
    // PV settings fields it drives.
    let srv = server("settings-js");
    let mut ex = Exchange {
        request: Cursor::new(b"GET /app.js HTTP/1.1\r\n\r\n".to_vec()),
        response: Vec::new(),
    };
    srv.serve(&mut ex, false);
    let response = String::from_utf8_lossy(&ex.response).into_owned();
    assert_eq!(response.split_whitespace().nth(1), Some("200"));
    assert!(response.contains("settings/solar"), "solar routing lost");
    assert!(response.contains("settings/base"), "base routing lost");
    assert!(
        response.contains("settings/authentication"),
        "authentication routing lost"
    );
    assert!(response.contains("pv_kwp_summary"), "kWp summary lost");
    assert!(response.contains("cfg_solar_mppts"), "MPPT field lost");
    assert!(
        response.contains("p_planner_settings"),
        "Plan-page planner options lost"
    );
    assert!(
        response.contains("emaldo_enable"),
        "Emaldo account switch lost"
    );
}

/// The Overview hides the devices a home does not have, so the status reply
/// says which ones are set up, and follows the settings when they change.
#[test]
fn status_says_which_devices_the_overview_draws() {
    let server = server("devices");
    let admin = login(&server, "", ADMIN_PW);

    // Config::default() has the built-in EV gun present; turn it off first.
    let mut cfg = server.cfg.get();
    cfg.hardware.ev_enabled = false;
    server.cfg.save(&cfg).unwrap();
    let (code, status) = send(&server, "GET", "/api/v1/status", &admin, Value::Null);
    assert_eq!(code, 200);
    assert_eq!(
        status["devices"],
        json!({ "solar": false, "ev": false, "keepon": false })
    );

    let mut cfg = server.cfg.get();
    cfg.hardware.display_ups_installed = true;
    cfg.policy.ocpp_charger.enabled = true;
    cfg.solar.enabled = true;
    server.cfg.save(&cfg).unwrap();
    let (_, status) = send(&server, "GET", "/api/v1/status", &admin, Value::Null);
    assert_eq!(
        status["devices"],
        json!({ "solar": true, "ev": true, "keepon": true })
    );
}

/// [gridrewards] Full HTTP path: auth gate, snapshot endpoint, and admin
/// commands scheduling/cancelling a balancing task through commands::dispatch.
#[test]
fn gridrewards_http_snapshot_and_commands() {
    let server = server("gridrewards");
    let cfg = server.cfg.clone();
    let telem = server.telem.clone();
    let ctrl = crate::control::Controller::new(
        cfg.clone(),
        telem.clone(),
        crate::bus::Bus::new(),
        cfg.dir(),
    );
    server.set_on_cmd(Arc::new(move |cmd, args| {
        let ctx = crate::commands::CmdCtx {
            cfg: cfg.clone(),
            telem: telem.clone(),
            ctrl: ctrl.clone(),
            walk: None,
            ev: None,
            source: "api",
        };
        crate::commands::dispatch(cmd, args, &ctx)
    }));
    let admin = login(&server, "", ADMIN_PW);

    // Unauthenticated read is refused.
    assert_eq!(
        send(&server, "GET", "/api/v1/gridrewards", "", Value::Null).0,
        401
    );
    assert_eq!(
        send(
            &server,
            "GET",
            "/api/v1/gridrewards/settlement",
            "",
            Value::Null
        )
        .0,
        401
    );
    let (code, snap) = send(&server, "GET", "/api/v1/gridrewards", &admin, Value::Null);
    assert_eq!(code, 200);
    assert!(snap["config"].get("enabled").is_none());
    assert_eq!(snap["tasks"], json!([]));
    {
        let mut c = server.cfg.get();
        c.vendor_cloud.enabled = true;
        server.cfg.save(&c).unwrap();
    }

    let (code, r) = send(
        &server,
        "POST",
        "/api/v1/cmd",
        &admin,
        json!({"cmd": "gridrewards_configure", "args": {"reward_mode": "ai"}}),
    );
    assert_eq!(code, 200, "{r}");
    let now = crate::telemetry::now_unix() as i64;
    let act = (now + 900 + 899) / 900 * 900;
    let (code, r) = send(
        &server,
        "POST",
        "/api/v1/cmd",
        &admin,
        json!({"cmd": "set_mfrr_schedule", "args": {
            "id": "http-mfrr", "kind": 11, "max_power": 1800,
            "start_time": act, "minutes": 15, "soc_preparation": true
        }}),
    );
    assert_eq!(code, 200, "{r}");

    let (_, snap) = send(&server, "GET", "/api/v1/gridrewards", &admin, Value::Null);
    assert_eq!(snap["config"]["reward_mode"], json!("ai"));
    assert_eq!(snap["tasks"].as_array().map(Vec::len), Some(1));
    assert_eq!(snap["tasks"][0]["id"], json!("http-mfrr"));
    assert_eq!(snap["tasks"][0]["preparation"]["enabled"], json!(true));

    let (code, _) = send(
        &server,
        "POST",
        "/api/v1/cmd",
        &admin,
        json!({"cmd": "gridrewards_task_cancel", "args": {"id": "http-mfrr"}}),
    );
    assert_eq!(code, 200);
    let (_, snap) = send(&server, "GET", "/api/v1/gridrewards", &admin, Value::Null);
    assert_eq!(snap["tasks"][0]["aborted"], json!(true));

    // Phase 4: settlement JSON + CSV endpoints answer for authenticated users.
    let (code, st) = send(
        &server,
        "GET",
        "/api/v1/gridrewards/settlement",
        &admin,
        Value::Null,
    );
    assert_eq!(code, 200);
    assert_eq!(st["count"], json!(0));
    let (code, _ctype, csv) = send_plain(
        &server,
        format!("GET /api/v1/gridrewards/settlement.csv HTTP/1.1\r\nAuthorization: Bearer {admin}\r\n\r\n"),
    );
    assert_eq!(code, 200);
    assert!(csv.starts_with("task_id,kind,start_unix"), "{csv}");
}

#[test]
fn preview_returns_409_busy_instead_of_queuing_behind_an_active_planner() {
    let server = server("preview-busy");
    let admin = login(&server, "", ADMIN_PW);
    // Other tests may briefly hold the global planner lock; wait for it.
    let mut lock_attempts = 0;
    let busy = loop {
        lock_attempts += 1;
        assert!(
            lock_attempts <= 500,
            "preview lock stayed busy for 5 s ({lock_attempts} attempts)"
        );
        match crate::planners::with_preview_lock(|| {
            send(
                &server,
                "POST",
                "/api/v1/preview",
                &admin,
                json!({"planner": "dp", "mode": "optimize"}),
            )
        }) {
            Ok(v) => break v,
            Err(_) => std::thread::sleep(std::time::Duration::from_millis(10)),
        }
    };
    assert_eq!(busy.0, 409, "expected HTTP 409, got {busy:?}");
    assert_eq!(busy.1["busy"], json!(true));
    assert_eq!(busy.1["ok"], json!(false));

    // Once the active run finishes, normal previews are accepted again (200
    // even if this bare test server has no price cache yet).
    let after = send(
        &server,
        "POST",
        "/api/v1/preview",
        &admin,
        json!({"planner": "greedy", "mode": "optimize"}),
    );
    assert_eq!(after.0, 200, "{after:?}");
}
