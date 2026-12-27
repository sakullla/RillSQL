use super::*;
use serde_json::{json, Value};

fn parse(file: Value) -> Vec<ProfileRow> {
    parse_dbeaver(&serde_json::to_vec(&file).unwrap()).unwrap()
}

fn postgres(config: Value) -> Value {
    json!({"name":"Reports","provider":"postgresql","driver":"postgres-jdbc","configuration":config})
}

fn single(config: Value) -> ProfileRow {
    parse(json!({"connections":{"one":postgres(config)}}))
        .pop()
        .unwrap()
}

#[test]
fn url_target_wins_and_no_password_or_raw_uri_survives() {
    let row = single(
        json!({"host":"fallback","port":"9","database":"wrong","user":"legacy",
        "url":"jdbc:postgresql://actual:test-db-pass@db.internal:6543/rep%6Frts?sslmode=disable&password=test-url-pass",
        "password":"test-plain-pass",
        "handlers":{"ssh_tunnel":{"type":"TUNNEL","enabled":true,"user":"relay",
            "password":"test-ssh-pass","properties":{"host":"bastion","authType":"PASSWORD","passphrase":"test-key-pass"}}}}),
    );
    let draft = row.draft.as_ref().unwrap();
    assert!(row.issues(draft).is_empty(), "{:?}", row.issues(draft));
    assert_eq!(
        (
            &*draft.host,
            &*draft.port,
            &*draft.database,
            &*draft.username
        ),
        ("db.internal", "6543", "reports", "actual")
    );
    assert!(draft.ssh_on);
    assert_eq!(draft.tls_mode, TlsMode::Off);
    let rendered = format!("{row:?} {}", serde_json::to_string(draft).unwrap());
    for secret in [
        "jdbc:",
        "test-db-pass",
        "test-url-pass",
        "test-plain-pass",
        "test-ssh-pass",
        "test-key-pass",
    ] {
        assert!(!rendered.contains(secret));
    }
    let mut edit = draft.clone();
    edit.ssh_on = false;
    edit.tls_mode = TlsMode::Verify;
    assert_eq!(row.issues(&edit).len(), 2);
}

#[test]
fn imports_keep_network_and_certificate_restrictions() {
    {
        let mut rows = parse(
            json!({"connections":{"sql":{"provider":"mysql","driver":"mysql8",
            "configuration":{"host":"db","user":"reader","handlers":{"mysql_ssl":{"enabled":true,
            "properties":{"ssl.sslMode":"VERIFY_IDENTITY","ssl.ca.cert":"${project.path}/ca.crt"}}}}}}}),
        );
        let row = rows.pop().unwrap();
        let mut draft = row.draft.clone().unwrap();
        assert_eq!(draft.ca_mode, CaMode::File);
        assert!(row.issues(&draft).iter().any(|e| e.field == "ca_file"));
        draft.ca_file = std::env::temp_dir()
            .join("ca.crt")
            .to_string_lossy()
            .into_owned();
        assert!(row.issues(&draft).is_empty());
        for cfg in [
            json!({"properties":{"sslmode":"verify-ca"}}),
            json!({"handlers":{"proxy":{"enabled":true}}}),
            json!({"config-profile":"VPN"}),
            json!({"handlers":{"ssh_tunnel":{"enabled":true,"properties":{"authType":"PASSWORD","host":"bastion","jumpServer.count":2}}}}),
            json!({"bootstrap":{"query":["set role restricted"]}}),
        ] {
            assert!(!single(cfg).blockers.is_empty());
        }
    }
    {
        let row = single(json!({"host":"local","port":"5432","database":"app"}));
        let mut filled = row.draft.clone().unwrap();
        assert!(row.notes.iter().any(|note| note.contains("可能回退到明文")));
        assert!(row
            .issues(&filled)
            .iter()
            .any(|issue| issue.field == "username"));
        filled.username = "test".into();
        filled.tls_mode = TlsMode::Off;
        assert!(row.issues(&filled).is_empty());
        let row =
            single(json!({"url":"jdbc:postgresql://local/app?sslmode=verify-full","user":"test"}));
        assert!(row
            .issues(&filled)
            .iter()
            .any(|issue| issue.field == "tls_mode"));
    }
    {
        for config in [
            json!({"url":"jdbc:postgresql://pg/app?sslmode=require"}),
            json!({"properties":{"sslmode":"verify-full"}}),
            json!({"properties":{"sslmode":"verify-ca"}}),
            json!({"properties":{"ssl":"true"}}),
            json!({"properties":{"sslrootcert":"ca.crt"}}),
            json!({"handlers":{"postgre_ssl":{"enabled":true,"properties":{"ssl.sslMode":"verify-full"}}}}),
        ] {
            let row = single(config);
            let mut draft = row.draft.clone().unwrap();
            draft.tls_mode = TlsMode::Off;
            assert!(row
                .issues(&draft)
                .iter()
                .any(|e| e.message.contains("回退到明文")));
        }
        for value in ["trust", "required", "disabled", "prefer", "unrecognized"] {
            assert!(!single(json!({"properties":{"sslmode":value}}))
                .blockers
                .is_empty());
        }
    }
}
