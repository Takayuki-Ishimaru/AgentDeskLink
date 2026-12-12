//! The old Node action classifier regressions (tests/action-classifier.test.ts) re-expressed
//! against the native public API. The WASM entry point and the lone-UTF-16-unit label cases are
//! specific to JavaScript and stay with the Node suite.
use adl_engine_core::action_classifier::{
    ActionFacts, ActionKind, DialogFacts, LabelLists, LinkFacts, Verdict, classify, is_containable,
    is_money_like, is_money_like_url,
};
use percent_encoding::percent_decode_str;
use serde_json::{Value, json};
use url::Url;

const ORIGIN: &str = "https://shop.example";

fn lists(allow: &[&str], deny: &[&str]) -> LabelLists {
    let owned = |entries: &[&str]| {
        entries
            .iter()
            .map(|entry| entry.to_string())
            .collect::<Vec<_>>()
    };
    LabelLists {
        allow: owned(allow),
        deny: owned(deny),
    }
}

fn button(name: &str) -> ActionFacts {
    ActionFacts {
        tag: "button".into(),
        input_type: "button".into(),
        name: name.into(),
        submitter_name: String::new(),
        search_form: false,
        link: None,
        dialog: None,
    }
}

/// A text entry, whose own label the native classifier blanks on Enter/Space.
fn text_entry(name: &str, submitter: &str, search_form: bool) -> ActionFacts {
    ActionFacts {
        tag: "input".into(),
        input_type: "search".into(),
        name: name.into(),
        submitter_name: submitter.into(),
        search_form,
        ..button("")
    }
}

fn in_dialog(facts: ActionFacts, name: &str) -> ActionFacts {
    ActionFacts {
        dialog: Some(DialogFacts { name: name.into() }),
        ..facts
    }
}

/// Builds the link facts as the page-world collector does (design A.4): decoded, lower-cased
/// path segments without one trailing extension, and the values of the action-like query keys.
fn link_facts(href: &str, page_origin: &str, download: bool) -> Option<LinkFacts> {
    let base = Url::parse(page_origin).ok()?;
    let url = base.join(href).ok()?;
    fn extension(segment: &str) -> &str {
        let bytes = segment.as_bytes();
        match segment.rfind('.') {
            Some(dot)
                if !bytes[dot + 1..].is_empty()
                    && bytes[dot + 1..].len() <= 8
                    && bytes[dot + 1..].iter().all(u8::is_ascii_alphanumeric) =>
            {
                &segment[..dot]
            }
            _ => segment,
        }
    }
    Some(LinkFacts {
        protocol: format!("{}:", url.scheme()),
        same_origin: url.origin() == base.origin(),
        download,
        segments: url
            .path_segments()
            .into_iter()
            .flatten()
            .filter(|segment| !segment.is_empty())
            .take(32)
            .map(|segment| {
                let decoded = percent_decode_str(segment).decode_utf8().ok();
                extension(decoded.as_deref().unwrap_or(segment)).to_lowercase()
            })
            .collect(),
        action_values: url
            .query_pairs()
            .filter(|(key, _)| {
                [
                    "action", "act", "cmd", "op", "do", "_method", "method", "task",
                ]
                .iter()
                .any(|allowed| key.eq_ignore_ascii_case(allowed))
            })
            .take(8)
            .map(|(_, value)| value.to_lowercase())
            .collect(),
    })
}

fn link_on(name: &str, href: &str, page_origin: &str, download: bool) -> ActionFacts {
    ActionFacts {
        tag: "a".into(),
        input_type: String::new(),
        name: name.into(),
        link: link_facts(href, page_origin, download),
        ..button("")
    }
}

fn link(name: &str, href: &str) -> ActionFacts {
    link_on(name, href, ORIGIN, false)
}

fn verdict(
    facts: &ActionFacts,
    action: &str,
    value: Option<&str>,
    user_lists: &LabelLists,
) -> Value {
    let kind = ActionKind::from_action(action, value);
    serde_json::to_value(classify(facts, kind, user_lists)).unwrap()
}

/// The native verdict, for callers such as `is_containable`.
fn raw(facts: &ActionFacts, action: &str, value: Option<&str>, user_lists: &LabelLists) -> Verdict {
    classify(facts, ActionKind::from_action(action, value), user_lists)
}

fn gated(reason: &str) -> Value {
    json!({ "consequential": true, "reason": reason })
}

fn ordinary(reason: Option<&str>) -> Value {
    json!({ "consequential": false, "reason": reason })
}

fn click(facts: &ActionFacts) -> Value {
    verdict(facts, "click", None, &lists(&[], &[]))
}

fn click_with(facts: &ActionFacts, allow: &[&str], deny: &[&str]) -> Value {
    verdict(facts, "click", None, &lists(allow, deny))
}

fn press(facts: &ActionFacts, key: &str) -> Value {
    verdict(facts, "press", Some(key), &lists(&[], &[]))
}

/// The rows of the Node corpus for a plain button on click.
fn buttons(rows: &[(&str, Value)]) {
    for (name, expected) in rows {
        assert_eq!(click(&button(name)), *expected, "button {name:?}");
    }
}

#[test]
fn legacy_vocabulary() {
    buttons(&[
        // The dismiss idiom: a bare cancel is ordinary, a cancel of a thing is not.
        ("Cancel", ordinary(None)),
        ("キャンセル", ordinary(None)),
        ("取消", ordinary(None)),
        ("取消し", ordinary(None)),
        ("取り消し", ordinary(None)),
        ("× Cancel", ordinary(None)),
        ("Ｃａｎｃｅｌ", ordinary(None)),
        ("Cancel Cancel", ordinary(None)), // aria-label and text both name the button
        ("Cancel order", gated("label")),
        ("注文をキャンセル", gated("label")),
        ("Cancel subscription", gated("label")),
        // Order idioms against order lookups.
        ("Sort order", ordinary(None)),
        ("Order details", ordinary(None)),
        ("Order history", ordinary(None)),
        ("My orders", ordinary(None)),
        ("注文履歴", ordinary(None)),
        ("注文詳細", ordinary(None)),
        ("Order", gated("label")),
        ("Order now", gated("label")),
        ("Place order", gated("label")),
        ("Complete your order", gated("label")),
        ("Reorder", gated("label")),
        ("Buy", gated("label")),
        ("Buy now", gated("label")),
        ("Buy it again", gated("label")),
        ("注文する", gated("label")),
        ("この内容で注文", gated("label")),
        // 登録 registers an account, it does not add to a list.
        ("お気に入りに登録", ordinary(None)),
        ("カレンダーに登録", ordinary(None)),
        ("登録済み", ordinary(None)),
        ("登録", gated("label")),
        ("会員登録", gated("label")),
        ("Register", gated("label")),
        ("Sign up", gated("label")),
        // Commit words alone are ordinary; the dialog decides (see affirmative_dialog_inheritance).
        ("確定", ordinary(None)),
        ("Confirm", ordinary(None)),
        ("OK", ordinary(None)),
        ("はい", ordinary(None)),
        // Delete / Remove, with the UI-chrome objects excluded.
        ("Delete", gated("label")),
        ("Delete Buy milk", gated("label")), // a ToDo delete stays gated
        ("Remove", gated("label")),
        ("Remove filter", ordinary(None)),
        ("Remove filters", ordinary(None)),
        ("Remove selection", ordinary(None)),
        // New verbs.
        ("Unsubscribe", gated("label")),
        ("Opt out", gated("label")),
        ("配信停止", gated("label")),
        ("登録解除", gated("label")),
        ("退会", gated("label")),
        ("Archive", gated("label")),
        ("Unarchive", gated("label")),
        ("アーカイブ", gated("label")),
        ("Reset", gated("label")),
        ("Reset password", gated("label")),
        ("Factory reset", gated("label")),
        ("リセット", gated("label")),
        ("Reset filters", ordinary(None)),
        ("Reset view", ordinary(None)),
        ("フィルターをリセット", ordinary(None)),
        ("Clear", gated("label")),
        ("Clear cart", gated("label")),
        ("Clear history", gated("label")),
        ("クリア", gated("label")),
        ("Clear filters", ordinary(None)),
        ("Clear all filters", ordinary(None)),
        ("Clear search", ordinary(None)),
        ("検索条件をクリア", ordinary(None)),
        ("Log out", gated("label")),
        ("Sign out", gated("label")),
        ("ログアウト", gated("label")),
        // Payment verbs against payment lookups.
        ("Payment methods", ordinary(None)),
        ("支払方法", ordinary(None)),
        ("決済履歴", ordinary(None)),
        ("Pay", gated("label")),
        ("Pay now", gated("label")),
        ("Make a payment", gated("label")),
        ("支払う", gated("label")),
    ]);
    // A to-do item that starts with "Buy" is ordinary: only the checkout idioms are gated.
    for name in [
        "Buy milk",
        "Buy groceries for the weekend",
        "buy-in meeting",
    ] {
        assert_eq!(click(&button(name)), ordinary(None), "{name:?}");
    }
    // "submit" is a signal only outside a search form.
    assert_eq!(click(&button("Submit")), gated("label"));
    assert_eq!(
        click(&ActionFacts {
            search_form: true,
            ..button("Submit")
        }),
        ordinary(None)
    );
    assert_eq!(
        click(&ActionFacts {
            search_form: true,
            ..button("Submit order")
        }),
        gated("label")
    );
}

#[test]
fn affirmative_dialog_inheritance() {
    for dialog in ["Delete this item?", "注文を確定しますか"] {
        for name in ["Confirm", "OK", "はい", "確定"] {
            assert_eq!(
                click(&in_dialog(button(name), dialog)),
                gated("dialog"),
                "{name:?} in {dialog:?}"
            );
        }
        assert_eq!(
            click(&in_dialog(button("Cancel"), dialog)),
            ordinary(None),
            "Cancel in {dialog:?}"
        );
    }
    // A name that repeats the affirmative idiom (aria-label + text) still inherits the dialog.
    assert_eq!(
        click(&in_dialog(button("OK OK"), "Delete this item?")),
        gated("dialog")
    );
    assert_eq!(
        click(&in_dialog(button("はい はい"), "注文を確定しますか")),
        gated("dialog")
    );
    assert_eq!(
        click(&in_dialog(button("OK for now"), "Delete this item?")),
        ordinary(None)
    );
    // An affirmative button in a harmless dialog stays ordinary.
    for dialog in ["Settings", "Order history", "Sort order", ""] {
        for name in ["OK", "Confirm", "確定"] {
            assert_eq!(
                click(&in_dialog(button(name), dialog)),
                ordinary(None),
                "{name:?} in {dialog:?}"
            );
        }
    }
    // Inheritance does not turn other labels into consequential ones.
    assert_eq!(
        click(&in_dialog(button("Close"), "Delete this item?")),
        ordinary(None)
    );
    assert_eq!(
        click(&in_dialog(button("Show details"), "Delete this item?")),
        ordinary(None)
    );
    // Only the verbs that may stay in the session are containable.
    let containable = |name: &str| {
        let facts = button(name);
        is_containable(
            &facts,
            ActionKind::Click,
            &raw(&facts, "click", None, &lists(&[], &[])),
        )
    };
    for name in [
        "Delete",
        "Remove",
        "Delete Buy milk",
        "削除",
        "削除する",
        "Delete account",
    ] {
        assert!(containable(name), "{name:?}");
    }
    for name in [
        "Delete and send",
        "Delete order",
        "Remove and pay",
        "Submit",
        "Send",
        "Archive",
        "Reset",
        "Go",
    ] {
        assert!(!containable(name), "{name:?}");
    }
    let in_consequential = |name: &str, dialog: &str| {
        let facts = in_dialog(button(name), dialog);
        is_containable(
            &facts,
            ActionKind::Click,
            &raw(&facts, "click", None, &lists(&[], &[])),
        )
    };
    assert!(in_consequential("OK", "Delete this item?"));
    assert!(!in_consequential("OK", "Delete and send?"));
    assert!(!in_consequential("OK", "注文を確定しますか"));
    let delete = button("Delete");
    let none = lists(&[], &[]);
    assert!(is_containable(
        &delete,
        ActionKind::ActivatePress,
        &raw(&delete, "press", Some("Enter"), &none)
    ));
    assert!(!is_containable(
        &delete,
        ActionKind::Select,
        &raw(&delete, "select", Some("x"), &none)
    ));
    assert!(!is_containable(
        &delete,
        ActionKind::Check,
        &raw(&delete, "check", None, &none)
    ));
    let denied = raw(&delete, "click", None, &lists(&[], &["Delete"]));
    assert!(
        !is_containable(&delete, ActionKind::Click, &denied),
        "the deny list is final"
    );
}

#[test]
fn navigation_links_and_query_actions() {
    // Same-origin navigation is not gated by the button vocabulary.
    for (name, href) in [
        ("How to cancel", "/help/how-to-cancel"),
        ("Order history", "/orders"),
        ("Order details", "/orders/42"),
        ("Pay bills", "/billing/pay"),
        ("Register", "/register"),
        ("Delete policy", "/legal/delete-policy"),
    ] {
        assert_eq!(click(&link(name, href)), ordinary(None), "{name:?} {href}");
    }
    // An imperative verb label is gated even when the destination looks like a page.
    for (name, href) in [
        ("Log out", "/account"),
        ("Unsubscribe", "/u/opaque123"),
        ("Delete", "/items/1"),
    ] {
        assert_eq!(
            click(&link(name, href)),
            gated("link_verb"),
            "{name:?} {href}"
        );
    }
    // An action word in the path or in an action-like query value is gated.
    for (name, href) in [
        ("Details", "/orders/42/cancel"),
        ("Go", "/logout"),
        ("Continue", "/x?action=delete"),
        ("Open", "/api/remove.php"),
    ] {
        assert_eq!(
            click(&link(name, href)),
            gated("link_url"),
            "{name:?} {href}"
        );
    }
    assert_eq!(
        click(&link_on("Report", "/reports/q3.pdf", ORIGIN, true)),
        gated("download")
    );
    // A cross-origin link keeps the full button vocabulary and its path is not judged.
    assert_eq!(
        click(&link("Order history", "https://other.example/orders")),
        ordinary(None)
    );
    assert_eq!(
        click(&link("Delete account", "https://other.example/account")),
        gated("label")
    );
    assert_eq!(
        click(&link("Details", "https://other.example/logout")),
        ordinary(None)
    );
    // javascript: and a missing href are classified like buttons.
    assert_eq!(click(&link("Delete", "javascript:void(0)")), gated("label"));
    assert_eq!(
        click(&link("Details", "javascript:void(0)")),
        ordinary(None)
    );
    assert_eq!(
        click(&ActionFacts {
            link: None,
            ..link("Delete", "/")
        }),
        gated("label")
    );
    // Extras: an icon-only link, whole-word URL segments and verbs that are not imperative.
    assert_eq!(click(&link("", "/logout")), gated("link_url"));
    assert_eq!(click(&link("", "/orders")), ordinary(None));
    assert_eq!(click(&link("Open", "/legal/delete-policy")), ordinary(None));
    assert_eq!(click(&link("Open", "/a/Logout.php")), gated("link_url"));
    assert_eq!(click(&link("Open", "/x?method=DELETE")), gated("link_url"));
    assert_eq!(click(&link("Open", "/x?next=delete")), ordinary(None));
    assert_eq!(click(&link("Deleted items", "/trash")), ordinary(None));
    assert_eq!(click(&link("Remove filters", "/products")), ordinary(None));
    assert_eq!(click(&link("削除", "/items/1")), gated("link_verb"));
    assert_eq!(click(&link("ログアウト", "/account")), gated("link_verb"));
}

#[test]
fn legacy_activation_keys() {
    let delete = button("Delete");
    // Only Enter/Space activate; other keys and non-activating actions are never gated.
    for key in ["Escape", "Tab", "ArrowDown", "Home"] {
        assert_eq!(press(&delete, key), ordinary(None), "{key}");
    }
    for (action, value) in [
        ("hover", None),
        ("scroll", None),
        ("back", None),
        ("navigate", None),
        ("read_state", None),
    ] {
        assert_eq!(
            verdict(&delete, action, value, &lists(&[], &[])),
            ordinary(None),
            "{action}"
        );
    }
    assert_eq!(press(&delete, "Enter"), gated("label"));
    assert_eq!(press(&delete, "Space"), gated("label"));
    // Enter activates the form submitter, not the label of the textbox being typed in.
    let textbox = text_entry("Delete reason", "", false);
    assert_eq!(
        verdict(&textbox, "fill", Some("x"), &lists(&[], &[])),
        ordinary(None)
    );
    assert_eq!(press(&textbox, "Enter"), ordinary(None));
    let textarea = ActionFacts {
        tag: "textarea".into(),
        input_type: "textarea".into(),
        ..textbox
    };
    assert_eq!(press(&textarea, "Enter"), ordinary(None));
    let submitting = ActionFacts {
        submitter_name: "Delete".into(),
        ..text_entry("Delete reason", "", false)
    };
    assert_eq!(press(&submitting, "Enter"), gated("label"));
    // Enter in a search form activates the Search submitter: ordinary.
    let field = ActionFacts {
        input_type: "search".into(),
        ..text_entry("Search products", "Search", true)
    };
    assert_eq!(press(&field, "Enter"), ordinary(None));
    // A custom button or checkbox is gated by its own label.
    let custom = ActionFacts {
        tag: "div".into(),
        input_type: String::new(),
        ..button("Delete")
    };
    assert_eq!(press(&custom, "Enter"), gated("label"));
    let checkbox = ActionFacts {
        tag: "input".into(),
        input_type: "checkbox".into(),
        ..button("Delete all")
    };
    assert_eq!(press(&checkbox, "Space"), gated("label"));
    // select and check are label-gated.
    let select = ActionFacts {
        tag: "select".into(),
        input_type: "select-one".into(),
        ..button("Delete order")
    };
    assert_eq!(
        verdict(&select, "select", Some("x"), &lists(&[], &[])),
        gated("label")
    );
    assert_eq!(
        verdict(&checkbox, "check", None, &lists(&[], &[])),
        gated("label")
    );
    let select_all = ActionFacts {
        tag: "input".into(),
        input_type: "checkbox".into(),
        ..button("Select all")
    };
    assert_eq!(
        verdict(&select_all, "check", None, &lists(&[], &[])),
        ordinary(None)
    );
}

#[test]
fn deny_before_allow_and_word_overlap() {
    // The allow list matches a whole label or a whole word, never a prefix.
    assert_eq!(
        click_with(&button("Delete Buy milk"), &["Delete"], &[]),
        ordinary(Some("allow_list"))
    );
    assert_eq!(
        click_with(&button("Delete"), &["Delete"], &[]),
        ordinary(Some("allow_list"))
    );
    assert_eq!(
        click_with(&button("Deleted"), &["Delete"], &[]),
        ordinary(None)
    );
    assert_eq!(
        click_with(&button("Delete Buy milk"), &["Del"], &[]),
        gated("label")
    );
    // Every label of the control has to be allowed.
    let submitter = ActionFacts {
        submitter_name: "Delete all".into(),
        ..button("Save")
    };
    assert_eq!(press(&submitter, "Enter"), gated("label"));
    assert_eq!(
        verdict(&submitter, "press", Some("Enter"), &lists(&["Save"], &[])),
        gated("label")
    );
    // A Japanese entry matches as a substring after the する strip.
    for entry in ["削除", "削除する"] {
        assert_eq!(
            click_with(&button("削除する"), &[entry], &[]),
            ordinary(Some("allow_list")),
            "{entry}"
        );
    }
    assert_eq!(
        click_with(&button("商品を削除"), &["削除"], &[]),
        ordinary(Some("allow_list"))
    );
    // The deny list beats the allow list and the dismiss idiom.
    assert_eq!(
        click_with(&button("Details"), &["Details"], &["Details"]),
        gated("deny_list")
    );
    assert_eq!(
        click_with(&button("Details"), &[], &["Details"]),
        gated("deny_list")
    );
    assert_eq!(
        click_with(&button("Cancel"), &[], &["cancel"]),
        gated("deny_list")
    );
    assert_eq!(
        click_with(&link("Order history", "/orders"), &[], &["order history"]),
        gated("deny_list")
    );
    assert_eq!(
        click_with(&button("Order history"), &[], &["履歴"]),
        ordinary(None)
    );
    assert_eq!(
        click_with(&button("注文履歴"), &[], &["履歴"]),
        gated("deny_list")
    );
    // An embedded phrase cannot hide an overlapping whole-word deny match.
    assert_eq!(
        click_with(&button("xgo go go"), &["xgo go go"], &["go go"]),
        gated("deny_list")
    );
    // The deny list only gates activating actions.
    let reason = text_entry("Reason", "", false);
    assert_eq!(
        verdict(&reason, "fill", Some("x"), &lists(&[], &["Reason"])),
        ordinary(None)
    );
    assert_eq!(
        click_with(&button("Reason"), &[], &["Reason"]),
        gated("deny_list")
    );
    // An allow list clears a link verb and a URL action word, never a download.
    let allow = ["Log out", "Go"];
    assert_eq!(
        click_with(&link("Log out", "/account"), &allow, &[]),
        ordinary(Some("allow_list"))
    );
    assert_eq!(
        click_with(&link("Go", "/logout"), &allow, &[]),
        ordinary(Some("allow_list"))
    );
    assert_eq!(
        click_with(&link_on("Log out", "/x.zip", ORIGIN, true), &allow, &[]),
        gated("download")
    );
    // Label classification of a submit button is independent of the form submission policy.
    let submit = ActionFacts {
        input_type: "submit".into(),
        ..button("Save")
    };
    assert_eq!(
        click_with(&submit, &["Save"], &[]),
        ordinary(Some("allow_list"))
    );
    assert_eq!(click(&submit), ordinary(None));
    // An allow list entry does not clear an unrelated label.
    assert_eq!(
        click_with(&button("Delete Buy milk"), &["Save"], &[]),
        gated("label")
    );
    assert_eq!(click_with(&button(""), &["Save"], &[]), ordinary(None));
}

#[test]
fn money_labels_and_urls() {
    for label in [
        "Purchase",
        "Buy now",
        "Buy",
        "Checkout",
        "Check out",
        "Pay",
        "Pay now",
        "Make a payment",
        "Place your order",
        "Complete order",
        "Order",
        "Order now",
        "Reorder",
        "Subscribe",
        "Transfer",
        "Withdraw",
        "Donate",
        "PlaceOrder",
        "購入",
        "購入する",
        "買う",
        "決済",
        "支払う",
        "注文する",
        "注文を確定",
        "振込",
        "送金",
        "申込",
        "申し込む",
        "契約する",
        "入金",
        "チャージ",
    ] {
        assert!(is_money_like(label), "{label:?}");
    }
    for label in [
        "Save",
        "Save profile",
        "Sort order",
        "Order history",
        "Buy milk",
        "Send",
        "Delete",
        "Submit",
        "Done",
        "Add task",
        "決済方法",
        "注文履歴",
        "契約内容",
        "保存",
        "",
        "   ",
    ] {
        assert!(!is_money_like(label), "{label:?}");
    }
    // Purchase and payment paths and action-style query values; an unparsable URL fails closed.
    for url in [
        "https://x.example/api/orders",
        "https://x.example/api/orders/17",
        "https://x.example/checkout",
        "https://x.example/pay.php",
        "https://x.example/a?action=purchase",
        "https://x.example/a?_method=refund",
        "https://x.example/Billing/",
        "https://x.example/%63heckout",
        "https://x.example/api/place-order",
        "https://x.example/api/placeOrder",
        "https://x.example/v1/subscriptions",
        &format!("https://x.example/{}-checkout", "a".repeat(400)),
        "not a url",
        "",
    ] {
        assert!(is_money_like_url(url), "{url}");
    }
    for url in [
        "https://x.example/api/tasks",
        "https://x.example/api/orderings",
        "https://x.example/items/1/remove",
        "https://x.example/?q=order",
        "https://x.example/profile?name=pay",
        "https://x.example/api/save",
    ] {
        assert!(!is_money_like_url(url), "{url}");
    }
    // Every label the tier vocabulary reads as a purchase or order idiom is money-like too.
    for label in [
        "Buy now",
        "Place your order",
        "Order now",
        "Reorder",
        "Make a payment",
    ] {
        assert_eq!(click(&button(label)), gated("label"), "{label:?}");
        assert!(is_money_like(label), "{label:?}");
    }
}
