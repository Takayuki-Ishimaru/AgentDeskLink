use super::*;

#[test]
fn recovery_visibility_empty_and_preparing_follow_host_state() {
    assert!(project(&json!({})).is_none());
    let hidden = project(&json!({ "browser": { "preparing": true } })).unwrap();
    assert_eq!(hidden, json!({ "visible": false }));
    let preparing = project(&json!({ "browser": { "failed": true, "preparing": true } })).unwrap();
    assert_eq!(preparing["visible"], true);
    assert_eq!(preparing["preparing"], true);
    assert_eq!(preparing["status"], json!([PREPARING]));
    assert_eq!(preparing["showInstalledEmpty"], true);
    assert_eq!(preparing["showAutomatic"], false);
    assert!(
        preparing["compatibility"]
            .as_str()
            .unwrap()
            .contains("the bundled Chromium")
    );
}

#[test]
fn using_label_hosts_and_expected_revision_keep_both_locales() {
    let view = project(&json!({
        "browser": {
            "using": {"id":"msedge","label":"Edge", "version":"130.1", "path":"<img src=x>"},
            "expected": {"playwright":"1.64.1","chromium":"156.0","revision":"1248"},
            "hosts": ["cdn.playwright.dev", "playwright.download.prss.microsoft.com", "<img src=x>"]
        }
    }))
    .unwrap();
    assert_eq!(
        view["status"],
        json!([USING, "Edge", "130.1", "<img src=x>"])
    );
    assert_eq!(view["hosts"][0]["note"], host_note("cdn.playwright.dev"));
    assert_eq!(
        view["hosts"][1]["note"],
        host_note("playwright.download.prss.microsoft.com")
    );
    assert_eq!(
        view["hosts"][2],
        json!({"name":"<img src=x>","note":host_note("custom")})
    );
    assert_eq!(view["showAutomatic"], true);
    assert_eq!(view["showInstalledEmpty"], false);
    let copy = view["compatibility"].as_str().unwrap();
    assert!(copy.contains("（Playwright 1.64.1）"));
    assert!(copy.contains("Chromium 156.0（リビジョン 1248）"));
    assert!(copy.contains("Chromium 156.0 (revision 1248)"));
}

#[test]
fn major_mismatch_and_disabled_selection_are_independent() {
    let view = project(&json!({
        "browser": {
            "using": {"id":"current"}, "expected":{"chromium":"156.0"},
            "installed":[
                {"id":"current","label":"Current","version":"130.0","usable":true},
                {"id":"equal","label":"Same","version":"156.2","usable":true},
                {"id":"unknown","label":"Unknown","version":"development","usable":true},
                {"id":"snap","label":"Snap","version":"130.0","usable":false,"note":"snap note"}
            ]
        }
    }))
    .unwrap();
    assert_eq!(view["installed"][0]["name"], "Current 130.0");
    assert_eq!(
        view["installed"][0]["choice"],
        json!({"id":"current","text":CHOOSE,"selected":true})
    );
    assert!(
        view["installed"][0]["notice"]
            .as_str()
            .unwrap()
            .contains("tested 156")
    );
    for index in [1, 2] {
        assert_eq!(view["installed"][index]["choice"]["selected"], false);
        assert_eq!(view["installed"][index]["notice"], Value::Null);
    }
    assert_eq!(view["installed"][3]["choice"], Value::Null);
    assert_eq!(view["installed"][3]["notice"], "snap note");
    assert_eq!(major("0156.0"), Some("0156"));
    assert_eq!(major("156"), None);
    assert_eq!(major("１５６.0"), None);
}
