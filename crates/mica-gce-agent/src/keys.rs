//! Which users get which SSH keys, read from the GCE metadata document.
//!
//! The keys are the `ssh-keys` attributes of the instance and the project (and
//! the older `sshKeys`), one `<user>:<type> <base64> [<comment>]` per line.
//! The project's keys count unless the instance sets `block-project-ssh-keys`
//! or carries `sshKeys`. A comment `google-ssh {"userName":..,"expireOn":..}`,
//! which gcloud and the console write, ends the key at `expireOn`. With
//! `enable-oslogin` set, on the instance or else on the project, no metadata
//! key counts.

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde_json::Value;

/// The key types sshd accepts in an authorized_keys line. Anything else,
/// including an options prefix such as `command="..."`, is refused.
const KEY_TYPES: &[&str] = &[
    "ssh-ed25519",
    "ssh-rsa",
    "ecdsa-sha2-nistp256",
    "ecdsa-sha2-nistp384",
    "ecdsa-sha2-nistp521",
    "sk-ssh-ed25519@openssh.com",
    "sk-ecdsa-sha2-nistp256@openssh.com",
];

/// The comment prefix of a key gcloud or the console added.
const GOOGLE_SSH: &str = "google-ssh ";

/// What the metadata asks for at one moment.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Desired {
    /// Each user's authorized_keys lines, in metadata order, without duplicates.
    pub users: BTreeMap<String, Vec<String>>,
    /// When the earliest key still in `users` expires.
    pub next_expiry: Option<Timestamp>,
    /// OS Login is on, so no metadata key is applied.
    pub oslogin: bool,
    /// Lines that were refused, with the reason, for the log.
    pub refused: Vec<String>,
}

/// One accepted key.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Key {
    pub user: String,
    /// `<type> <base64>[ <comment>]`, as written to authorized_keys.
    pub line: String,
    pub expires: Option<Timestamp>,
}

/// A user name the agent will create, mica-accounts' login name rule:
/// `[a-z_][a-z0-9_-]{0,31}`.
pub fn valid_user(name: &str) -> bool {
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return false;
    };
    name.len() <= 32
        && (first.is_ascii_lowercase() || first == '_')
        && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || "_-".contains(c))
}

/// A metadata attribute as a boolean, as Google's agent reads them.
fn truthy(value: Option<&Value>) -> Option<bool> {
    let text = value?.as_str()?.trim().to_ascii_lowercase();
    Some(matches!(text.as_str(), "true" | "1" | "yes" | "y" | "on"))
}

fn attribute<'a>(metadata: &'a Value, scope: &str, name: &str) -> Option<&'a Value> {
    metadata.get(scope)?.get("attributes")?.get(name)
}

/// Parse one metadata line. `Ok(None)` is a blank line.
pub fn parse_line(line: &str) -> Result<Option<Key>, String> {
    let line = line.trim();
    if line.is_empty() {
        return Ok(None);
    }
    if line.chars().any(char::is_control) {
        return Err("a control character".into());
    }
    let (user, rest) = line.split_once(':').ok_or("no `<user>:`")?;
    if !valid_user(user) {
        return Err(format!(
            "user name `{user}` is not [a-z_][a-z0-9_-]{{0,31}}"
        ));
    }
    let mut fields = rest.split_whitespace();
    let kind = fields.next().ok_or("no key type")?;
    if !KEY_TYPES.contains(&kind) {
        return Err(format!("key type `{kind}` is not accepted"));
    }
    let blob = fields.next().ok_or("no key")?;
    if !blob
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "+/=".contains(c))
    {
        return Err("the key is not base64".into());
    }
    let comment = fields.collect::<Vec<_>>().join(" ");
    let expires = match comment.strip_prefix(GOOGLE_SSH) {
        Some(json) => expire_on(json)?,
        None => None,
    };
    let mut written = format!("{kind} {blob}");
    if !comment.is_empty() {
        written.push(' ');
        written.push_str(&comment);
    }
    Ok(Some(Key {
        user: user.to_string(),
        line: written,
        expires,
    }))
}

/// The `expireOn` of a google-ssh comment. gcloud writes `+0000`; RFC 3339
/// offsets are read too. A comment that is not this JSON refuses the key.
fn expire_on(json: &str) -> Result<Option<Timestamp>, String> {
    let value: Value =
        serde_json::from_str(json).map_err(|err| format!("google-ssh comment: {err}"))?;
    let Some(text) = value.get("expireOn") else {
        return Ok(None);
    };
    let text = text.as_str().ok_or("google-ssh expireOn is not a string")?;
    read_time(text)
        .map(Some)
        .ok_or_else(|| format!("google-ssh expireOn `{text}` is not a time"))
}

/// An `expireOn` time, read exactly as the agent always has (chrono's
/// `%Y-%m-%dT%H:%M:%S%.f%z`, else its RFC 3339): jiff's own parsers take
/// other forms, so the two are spelled out here and jiff only does the
/// calendar. A leap second (second 60) is the instant after second 59;
/// fraction digits past nanoseconds are dropped.
fn read_time(text: &str) -> Option<Timestamp> {
    let fields = gcloud_form(text).or_else(|| rfc3339(text))?;
    let leap = fields.second == 60;
    let civil = jiff::civil::DateTime::new(
        fields.year,
        fields.month,
        fields.day,
        fields.hour,
        fields.minute,
        if leap { 59 } else { fields.second },
        fields.nanos,
    )
    .ok()?;
    let at = jiff::tz::Offset::from_seconds(fields.offset)
        .ok()?
        .to_timestamp(civil)
        .ok()?;
    if leap {
        at.checked_add(jiff::SignedDuration::from_secs(1)).ok()
    } else {
        Some(at)
    }
}

/// The fields of a time as written, before any calendar check.
struct Fields {
    year: i16,
    month: i8,
    day: i8,
    hour: i8,
    minute: i8,
    second: i8,
    nanos: i32,
    /// Seconds east of UTC.
    offset: i32,
}

/// A cursor over the text of a time.
struct Cursor<'a>(&'a str);

impl Cursor<'_> {
    fn literal(&mut self, c: char) -> Option<()> {
        self.0 = self.0.strip_prefix(c)?;
        Some(())
    }

    fn skip_whitespace(&mut self) {
        self.0 = self.0.trim_start();
    }

    /// At least `min` and at most `max` ASCII digits, as many as there are.
    fn digits(&mut self, min: usize, max: usize) -> Option<i32> {
        let count = self
            .0
            .bytes()
            .take(max)
            .take_while(u8::is_ascii_digit)
            .count();
        if count < min {
            return None;
        }
        let (digits, rest) = self.0.split_at(count);
        self.0 = rest;
        digits.parse().ok()
    }

    /// `.` and one or more digits, as nanoseconds, or nothing.
    fn fraction(&mut self) -> Option<i32> {
        let Some(rest) = self.0.strip_prefix('.') else {
            return Some(0);
        };
        let count = rest.bytes().take_while(u8::is_ascii_digit).count();
        if count == 0 {
            return None;
        }
        let mut kept = rest[..count.min(9)].to_string();
        while kept.len() < 9 {
            kept.push('0');
        }
        self.0 = &rest[count..];
        kept.parse().ok()
    }

    /// `+` or `-`: the sign, or None.
    fn sign(&mut self) -> Option<i32> {
        let sign = match self.0.chars().next()? {
            '+' => 1,
            '-' => -1,
            _ => return None,
        };
        self.0 = &self.0[1..];
        Some(sign)
    }
}

fn small(n: i32) -> Option<i8> {
    i8::try_from(n).ok()
}

/// chrono's `%Y-%m-%dT%H:%M:%S%.f%z`: whitespace may come before each
/// number and before the offset; the year has an optional sign and one to
/// four digits, the other fields one or two; the offset is `+hh` and `mm`
/// with an optional `:` and whitespace between.
fn gcloud_form(text: &str) -> Option<Fields> {
    let mut c = Cursor(text);
    c.skip_whitespace();
    let year_sign = c.sign().unwrap_or(1);
    let year = i16::try_from(year_sign * c.digits(1, 4)?).ok()?;
    let next = |c: &mut Cursor, before: char| {
        c.literal(before)?;
        c.skip_whitespace();
        small(c.digits(1, 2)?)
    };
    let month = next(&mut c, '-')?;
    let day = next(&mut c, '-')?;
    let hour = next(&mut c, 'T')?;
    let minute = next(&mut c, ':')?;
    let second = next(&mut c, ':')?;
    let nanos = c.fraction()?;
    c.skip_whitespace();
    let sign = c.sign()?;
    let hours = c.digits(2, 2)?;
    c.skip_whitespace();
    let _ = c.literal(':');
    c.skip_whitespace();
    let minutes = c.digits(2, 2)?;
    if !c.0.is_empty() {
        return None;
    }
    Some(Fields {
        year,
        month,
        day,
        hour,
        minute,
        second,
        nanos,
        offset: sign * offset_seconds(hours, minutes)?,
    })
}

/// chrono's RFC 3339: `YYYY-MM-DD`, `T`, `t` or a space, `hh:mm:ss`, an
/// optional fraction, then `Z`, `z` or `+hh:mm`; no whitespace elsewhere.
fn rfc3339(text: &str) -> Option<Fields> {
    let mut c = Cursor(text);
    let year = i16::try_from(c.digits(4, 4)?).ok()?;
    c.literal('-')?;
    let month = small(c.digits(2, 2)?)?;
    c.literal('-')?;
    let day = small(c.digits(2, 2)?)?;
    let rest = c.0.strip_prefix(['T', 't', ' '])?;
    c.0 = rest;
    let hour = small(c.digits(2, 2)?)?;
    c.literal(':')?;
    let minute = small(c.digits(2, 2)?)?;
    c.literal(':')?;
    let second = small(c.digits(2, 2)?)?;
    let nanos = c.fraction()?;
    let offset = if c.0 == "Z" || c.0 == "z" {
        0
    } else {
        let sign = c.sign()?;
        let hours = c.digits(2, 2)?;
        c.literal(':')?;
        let minutes = c.digits(2, 2)?;
        if !c.0.is_empty() {
            return None;
        }
        sign * offset_seconds(hours, minutes)?
    };
    Some(Fields {
        year,
        month,
        day,
        hour,
        minute,
        second,
        nanos,
        offset,
    })
}

/// An offset in seconds, as chrono read it: hours up to 23, minutes up to 59.
fn offset_seconds(hours: i32, minutes: i32) -> Option<i32> {
    (hours < 24 && minutes < 60).then_some(hours * 3600 + minutes * 60)
}

/// The keys and users the metadata document asks for at `now`.
pub fn desired(metadata: &Value, now: Timestamp) -> Desired {
    let mut out = Desired {
        oslogin: truthy(attribute(metadata, "instance", "enable-oslogin"))
            .or_else(|| truthy(attribute(metadata, "project", "enable-oslogin")))
            .unwrap_or(false),
        ..Desired::default()
    };
    if out.oslogin {
        return out;
    }
    let legacy = attribute(metadata, "instance", "sshKeys").is_some();
    let block = legacy
        || truthy(attribute(metadata, "instance", "block-project-ssh-keys")).unwrap_or(false);
    let mut sources = vec![("instance", "ssh-keys"), ("instance", "sshKeys")];
    if !block {
        sources.extend([("project", "ssh-keys"), ("project", "sshKeys")]);
    }
    for (scope, name) in sources {
        let Some(text) = attribute(metadata, scope, name).and_then(Value::as_str) else {
            continue;
        };
        for line in text.lines() {
            match parse_line(line) {
                Ok(None) => {}
                Ok(Some(key)) if key.expires.is_some_and(|at| at <= now) => {}
                Ok(Some(key)) => {
                    if let Some(at) = key.expires {
                        out.next_expiry = Some(out.next_expiry.map_or(at, |next| next.min(at)));
                    }
                    let lines = out.users.entry(key.user).or_default();
                    if !lines.contains(&key.line) {
                        lines.push(key.line);
                    }
                }
                Err(reason) => out.refused.push(format!("{scope} {name}: {reason}")),
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ED: &str = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIOtest";
    const RSA: &str = "ssh-rsa AAAAB3NzaC1yc2EAAAADAQABAAABAQtest";

    fn at(text: &str) -> Timestamp {
        text.parse().unwrap()
    }

    fn meta(instance: Value, project: Value) -> Value {
        json!({"instance": {"attributes": instance}, "project": {"attributes": project}})
    }

    /// Golden `expireOn` readings, pinned before chrono goes so its
    /// replacement reads every string the same: (text, the instant as Unix
    /// seconds and nanoseconds) or None for a refused one. gcloud and the
    /// console write `+0000`.
    #[test]
    fn expire_on_readings_are_pinned() {
        let cases: &[(&str, Option<(i64, u32)>)] = &[
            ("2026-11-08T12:00:00+0000", Some((1_794_139_200, 0))),
            (
                "2026-11-08T12:00:00.123456+0000",
                Some((1_794_139_200, 123_456_000)),
            ),
            ("2026-11-08T12:00:00-0130", Some((1_794_144_600, 0))),
            ("2026-11-08T12:00:00+01:00", Some((1_794_135_600, 0))),
            ("2026-11-08T12:00:00Z", Some((1_794_139_200, 0))),
            (
                "2026-11-08T12:00:00.5+01:00",
                Some((1_794_135_600, 500_000_000)),
            ),
            // chrono's RFC 3339 reading also takes a lower-case `t`/`z`
            // and a space for the `T`; a replacement must too.
            ("2026-11-08t12:00:00z", Some((1_794_139_200, 0))),
            ("2026-11-08 12:00:00+00:00", Some((1_794_139_200, 0))),
            ("2026-11-08T12:00:00", None),
            ("2026-11-08", None),
            ("", None),
            ("2026-02-30T00:00:00+0000", None),
            ("2026-11-08T24:00:00+0000", None),
            // Edge forms, pinned as chrono reads them.
            ("2026-11-08T12:00Z", None),
            ("2026-11-08T12:00:00+01", None),
            // Digits past nanoseconds are dropped.
            (
                "2026-11-08T12:00:00.1234567891+0000",
                Some((1_794_139_200, 123_456_789)),
            ),
            ("2026-11-08T12:00:00,5Z", None),
            ("20261108T120000Z", None),
            ("+002026-11-08T12:00:00Z", None),
            ("2026-11-08T12:00:00+00:00[UTC]", None),
            (" 2026-11-08T12:00:00Z", None),
            ("2026-11-08T12:00:00Z ", None),
            // chrono's `%Y-%m-%dT%H:%M:%S%.f%z` reading: whitespace before
            // numbers and the offset, unpadded fields, a signed year, and
            // `:` or whitespace inside the offset; `t` only with RFC 3339.
            (" 2026-11-08T12:00:00+0000", Some((1_794_139_200, 0))),
            ("2026-11-08T 12:00:00 +0000", Some((1_794_139_200, 0))),
            ("2026-1-8T1:2:3+0000", Some((1_767_834_123, 0))),
            ("+2026-11-08T12:00:00+0000", Some((1_794_139_200, 0))),
            ("2026-11-08T12:00:00+00 00", Some((1_794_139_200, 0))),
            ("2026-11-08T12:00:00+05:30", Some((1_794_119_400, 0))),
            ("2026-11-08t12:00:00+0000", None),
            ("2026 -11-08T12:00:00+0000", None),
            ("20260-11-08T12:00:00+0000", None),
            ("2026-11-08T12:00:00+ 0000", None),
            ("2026-11-08T12:00:00+0000 ", None),
            ("2026-11-08T12:00:00+2400", None),
            // A leap second reads as the instant after 23:59:59.
            ("2026-12-31T23:59:60Z", Some((1_798_761_600, 0))),
            ("2026-12-31T23:59:60+0000", Some((1_798_761_600, 0))),
        ];
        let mut wrong = Vec::new();
        for (text, want) in cases {
            let got = expire_on(&json!({"expireOn": text}).to_string())
                .ok()
                .flatten()
                .map(|at| (at.as_second(), at.subsec_nanosecond().unsigned_abs()));
            if got != *want {
                wrong.push(format!("`{text}`: {got:?}, want {want:?}"));
            }
        }
        assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    }

    #[test]
    fn a_plain_line_keeps_its_comment() {
        let key = parse_line(&format!("alice:{ED} alice@laptop"))
            .unwrap()
            .unwrap();
        assert_eq!(key.user, "alice");
        assert_eq!(key.line, format!("{ED} alice@laptop"));
        assert_eq!(key.expires, None);
    }

    #[test]
    fn a_google_ssh_comment_carries_the_expiry() {
        let line = format!(
            r#"bob:{RSA} google-ssh {{"userName":"bob@example.com","expireOn":"2026-11-08T12:00:00+0000"}}"#
        );
        let key = parse_line(&line).unwrap().unwrap();
        assert_eq!(key.expires, Some(at("2026-11-08T12:00:00Z")));
        let rfc = format!(r#"bob:{RSA} google-ssh {{"expireOn":"2026-11-08T12:00:00.5+01:00"}}"#);
        assert!(parse_line(&rfc).unwrap().unwrap().expires.is_some());
        let none = format!(r#"bob:{RSA} google-ssh {{"userName":"bob@example.com"}}"#);
        assert_eq!(parse_line(&none).unwrap().unwrap().expires, None);
    }

    #[test]
    fn bad_lines_are_refused() {
        for line in [
            ED.to_string(),
            format!("Alice:{ED}"),
            format!("root user:{ED}"),
            format!("a.b:{ED}"),
            format!("{}:{ED}", "a".repeat(33)),
            "alice:ssh-dss AAAA".to_string(),
            format!("alice:command=\"sh\" {ED}"),
            "alice:ssh-ed25519".to_string(),
            "alice:ssh-ed25519 AAAA$bad".to_string(),
            format!("alice:{ED} a\u{7}b"),
            format!(r#"alice:{ED} google-ssh {{"expireOn":"tomorrow"}}"#),
            format!("alice:{ED} google-ssh not-json"),
        ] {
            assert!(parse_line(&line).is_err(), "{line}");
        }
        assert_eq!(parse_line("   ").unwrap(), None);
    }

    #[test]
    fn instance_and_project_keys_merge_per_user() {
        let m = meta(
            json!({"ssh-keys": format!("alice:{ED}\nbob:{RSA}\n\nalice:{ED}")}),
            json!({"ssh-keys": format!("alice:{RSA}\ncarol:{ED}")}),
        );
        let d = desired(&m, at("2026-01-01T00:00:00Z"));
        assert_eq!(d.users["alice"], vec![ED.to_string(), RSA.to_string()]);
        assert_eq!(d.users["bob"], vec![RSA.to_string()]);
        assert_eq!(d.users["carol"], vec![ED.to_string()]);
        assert!(d.refused.is_empty());
        assert!(!d.oslogin);
    }

    #[test]
    fn block_project_ssh_keys_and_legacy_sshkeys_drop_the_project() {
        let project = json!({"ssh-keys": format!("carol:{ED}")});
        for instance in [
            json!({"ssh-keys": format!("alice:{ED}"), "block-project-ssh-keys": "TRUE"}),
            json!({"sshKeys": format!("alice:{ED}")}),
        ] {
            let d = desired(&meta(instance, project.clone()), Timestamp::now());
            assert_eq!(d.users.keys().collect::<Vec<_>>(), ["alice"]);
        }
        let open = json!({"ssh-keys": format!("alice:{ED}"), "block-project-ssh-keys": "false"});
        let d = desired(&meta(open, project), Timestamp::now());
        assert_eq!(d.users.keys().collect::<Vec<_>>(), ["alice", "carol"]);
    }

    #[test]
    fn expired_keys_drop_and_the_next_expiry_is_the_earliest() {
        let key = |user: &str, when: &str| {
            format!(r#"{user}:{ED} google-ssh {{"userName":"x","expireOn":"{when}"}}"#)
        };
        let lines = [
            key("old", "2026-01-01T00:00:00+0000"),
            key("soon", "2026-06-01T00:00:00+0000"),
            key("later", "2026-09-01T00:00:00+0000"),
            format!("forever:{ED}"),
        ]
        .join("\n");
        let m = meta(json!({ "ssh-keys": lines }), json!({}));
        let d = desired(&m, at("2026-03-01T00:00:00Z"));
        assert_eq!(
            d.users.keys().collect::<Vec<_>>(),
            ["forever", "later", "soon"]
        );
        assert_eq!(d.next_expiry, Some(at("2026-06-01T00:00:00Z")));
        let d = desired(&m, at("2026-06-01T00:00:00Z"));
        assert_eq!(d.users.keys().collect::<Vec<_>>(), ["forever", "later"]);
    }

    #[test]
    fn enable_oslogin_applies_no_key() {
        let keys = json!({"ssh-keys": format!("alice:{ED}")});
        let mut on = keys.clone();
        on["enable-oslogin"] = json!("true");
        assert!(
            desired(&meta(on, json!({})), Timestamp::now())
                .users
                .is_empty()
        );
        let d = desired(
            &meta(keys.clone(), json!({"enable-oslogin": "TRUE"})),
            Timestamp::now(),
        );
        assert!(d.oslogin && d.users.is_empty());
        // The instance's value overrides the project's.
        let mut off = keys;
        off["enable-oslogin"] = json!("false");
        let d = desired(
            &meta(off, json!({"enable-oslogin": "true"})),
            Timestamp::now(),
        );
        assert!(!d.oslogin);
        assert_eq!(d.users.len(), 1);
    }

    #[test]
    fn refused_lines_are_reported_and_the_rest_applies() {
        let m = meta(
            json!({"ssh-keys": format!("alice:{ED}\nBAD:{ED}")}),
            json!({}),
        );
        let d = desired(&m, Timestamp::now());
        assert_eq!(d.users.len(), 1);
        assert_eq!(d.refused.len(), 1);
        assert!(d.refused[0].starts_with("instance ssh-keys: "));
    }

    #[test]
    fn no_metadata_is_no_users() {
        assert_eq!(desired(&json!({}), Timestamp::now()), Desired::default());
    }
}
