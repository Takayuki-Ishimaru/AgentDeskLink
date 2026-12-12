use serde::{Deserialize, Serialize};

const HOP_HEADERS: &[&str] = &[
    "connection",
    "keep-alive",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
    "content-length",
    "content-encoding",
    "host",
    "set-cookie",
];

fn should_forward(name: &str) -> bool {
    name != "__proto__" && !HOP_HEADERS.iter().any(|hop| name.eq_ignore_ascii_case(hop))
}

#[derive(Serialize)]
pub struct RequestHeaders {
    headers: Vec<(String, String)>,
    max_body: usize,
}

pub fn request_headers(
    headers: Vec<(String, String)>,
    host: String,
    resource_type: Option<String>,
) -> RequestHeaders {
    let mut headers: Vec<_> = headers
        .into_iter()
        .filter(|(name, _)| should_forward(name) && !name.eq_ignore_ascii_case("accept-encoding"))
        .collect();
    headers.push(("host".into(), host));
    headers.push(("accept-encoding".into(), "identity".into()));
    // Only the trusted resource type can select the larger budget.
    let max_body = match resource_type.as_deref() {
        Some("script" | "stylesheet") => 20 * 1024 * 1024,
        _ => 2 * 1024 * 1024,
    };
    RequestHeaders { headers, max_body }
}

#[derive(Deserialize)]
#[serde(untagged)]
pub enum IncomingHeader {
    Single(String),
    Many(Vec<String>),
}

pub fn response_headers(
    headers: Vec<(String, Option<IncomingHeader>)>,
    cookies: Vec<String>,
) -> Vec<(String, String)> {
    let mut out: Vec<_> = headers
        .into_iter()
        .filter_map(|(name, value)| {
            if !should_forward(&name) {
                return None;
            }
            let value = match value? {
                IncomingHeader::Single(value) => value,
                IncomingHeader::Many(values) => values.join(", "),
            };
            Some((name, value))
        })
        .collect();
    if !cookies.is_empty() {
        out.push(("set-cookie".into(), cookies.join("\n")));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn untrusted_headers_cannot_change_pinned_request_host_or_body_limit() {
        let input = [
            ("Host", "wrong.test"),
            ("Connection", "upgrade"),
            ("proxy-authorization", "secret"),
            ("__proto__", "ignored"),
            ("accept-encoding", "gzip"),
            ("Accept-Encoding", "br"),
            ("content-type", "application/javascript"),
            ("cookie", "session=allowed"),
        ];
        let checked = request_headers(
            input.map(|(k, v)| (k.into(), v.into())).to_vec(),
            "original.test:3000".into(),
            Some("xhr".into()),
        );
        assert_eq!(checked.max_body, 2 * 1024 * 1024);
        assert_eq!(
            checked.headers,
            [
                ("content-type".into(), "application/javascript".into()),
                ("cookie".into(), "session=allowed".into()),
                ("host".into(), "original.test:3000".into()),
                ("accept-encoding".into(), "identity".into()),
            ]
        );
    }

    #[test]
    fn response_cookie_lines_stay_separate_and_decoded_lengths_are_dropped() {
        let checked = response_headers(
            vec![
                (
                    "content-length".into(),
                    Some(IncomingHeader::Single("10".into())),
                ),
                (
                    "Content-Encoding".into(),
                    Some(IncomingHeader::Single("gzip".into())),
                ),
                (
                    "set-cookie".into(),
                    Some(IncomingHeader::Single("duplicate".into())),
                ),
                (
                    "x-adl".into(),
                    Some(IncomingHeader::Many(vec!["a".into(), "b".into()])),
                ),
                ("missing".into(), None),
            ],
            vec!["visit=redirect".into(), "visit=final".into()],
        );
        assert_eq!(
            checked,
            [
                ("x-adl".into(), "a, b".into()),
                ("set-cookie".into(), "visit=redirect\nvisit=final".into())
            ]
        );
    }
}
