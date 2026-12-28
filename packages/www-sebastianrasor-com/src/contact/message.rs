use hickory_resolver::{
    TokioResolver,
    lookup::Lookup,
    proto::rr::{Name, RData},
};
use idna::AsciiDenyList;
use lettre::{
    Address, Message,
    message::{Mailbox, SinglePart},
};
use mail_parser::{Address as ParsedAddress, HeaderName, HeaderValue, MessageParser};

use super::Error;

const MAX_MESSAGE_BODY_BYTES: usize = 32 * 1024;
const MAX_HEADER_CHARS: usize = 200;
const DEFAULT_SUBJECT: &str = "Website Message";
const FROM_DISPLAY_NAME: &str = "Website Contact";

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub(super) enum ParseError {
    #[error("The From header is required.")]
    MissingFrom,
    #[error("The message body is required.")]
    MissingBody,
    #[error("Header values exceed the maximum allowed length.")]
    HeaderTooLong,
    #[error("Header values cannot contain control characters.")]
    InvalidHeader,
    #[error("The message body exceeds the maximum allowed length.")]
    BodyTooLong,
    #[error("Invalid sender email address.")]
    InvalidEmail,
}

fn parse_header(raw: Option<&str>) -> Result<Option<&str>, ParseError> {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(None);
    };
    if s.chars().nth(MAX_HEADER_CHARS).is_some() {
        return Err(ParseError::HeaderTooLong);
    }
    if s.chars().any(|c| c != '\t' && c.is_control()) {
        return Err(ParseError::InvalidHeader);
    }
    Ok(Some(s))
}

const fn is_unsafe_display_char(c: char) -> bool {
    matches!(
        c,
        '"' | '<'
            | '>'
            | '\\'
            | '\u{061C}'
            | '\u{200B}'..='\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2060}'..='\u{2069}'
            | '\u{FEFF}'
    ) || (c != '\t' && c.is_control())
}

fn parse_display_name(raw: Option<&str>) -> Result<Option<String>, ParseError> {
    let Some(header) = parse_header(raw)? else {
        return Ok(None);
    };
    let cleaned: String = header
        .chars()
        .filter(|&c| !is_unsafe_display_char(c))
        .map(|c| if c == '\t' { ' ' } else { c })
        .collect();
    let normalized = cleaned.split_whitespace().collect::<Vec<_>>().join(" ");
    Ok((!normalized.is_empty()).then_some(normalized))
}

fn parse_sender(raw: &str) -> Option<(Address, Name)> {
    let (user, raw_domain) = raw.rsplit_once('@')?;
    let domain = idna::domain_to_ascii_cow(raw_domain.as_bytes(), AsciiDenyList::STD3).ok()?;

    if !psl::domain(domain.as_bytes()).is_some_and(|d| d.suffix().is_known())
        || dispocheck::is_disposable_domain(&domain)
    {
        return None;
    }

    let mut fqdn = Name::from_ascii(&domain).ok()?;
    fqdn.set_fqdn(true);
    Some((Address::new(user, domain).ok()?, fqdn))
}

fn has_routable_mx(mx: &Lookup) -> bool {
    mx.answers()
        .iter()
        .any(|r| matches!(&r.data, RData::MX(m) if !m.exchange.is_root()))
}

pub(super) async fn verify_mx(fqdn: Name, resolver: &TokioResolver) -> Result<(), Error> {
    match resolver.mx_lookup(fqdn).await {
        Ok(mx) if has_routable_mx(&mx) => Ok(()),
        Ok(_) => Err(ParseError::InvalidEmail.into()),
        Err(e) if e.is_no_records_found() => Err(ParseError::InvalidEmail.into()),
        Err(e) => {
            tracing::warn!(error = %super::format_error_chain(&e), "sender domain DNS verification failed");
            Err(Error::Dns(e))
        }
    }
}

#[derive(Debug)]
pub(super) struct Submission {
    reply_to: Mailbox,
    fqdn: Name,
    subject: String,
    body: String,
}

impl Submission {
    pub(super) fn parse(data: &[u8]) -> Result<Self, ParseError> {
        let msg = MessageParser::new()
            .parse(data)
            .ok_or(ParseError::MissingBody)?;

        let mut from = msg.headers().all(HeaderName::From).map(|h| h.value());
        let list = match (from.next(), from.next()) {
            (None, _) => return Err(ParseError::MissingFrom),
            (Some(HeaderValue::Address(list)), None) => list,
            _ => return Err(ParseError::InvalidEmail),
        };
        let mut addrs = list.iter();
        let (Some(ParsedAddress::Mailbox(mb)), None) = (addrs.next(), addrs.next()) else {
            return Err(ParseError::InvalidEmail);
        };

        let name = parse_display_name(mb.name())?;
        let (address, fqdn) = mb
            .address()
            .and_then(parse_sender)
            .ok_or(ParseError::InvalidEmail)?;
        let subject = parse_header(msg.subject())?.map_or_else(
            || DEFAULT_SUBJECT.to_owned(),
            |s| format!("{DEFAULT_SUBJECT}: {s}"),
        );
        let body = msg
            .body_text(0)
            .filter(|b| !b.trim().is_empty())
            .ok_or(ParseError::MissingBody)?;
        if body.len() > MAX_MESSAGE_BODY_BYTES {
            return Err(ParseError::BodyTooLong);
        }

        Ok(Self {
            reply_to: Mailbox::new(name, address),
            fqdn,
            subject,
            body: body.into_owned(),
        })
    }

    pub(super) const fn fqdn(&self) -> &Name {
        &self.fqdn
    }

    pub(super) fn into_message(self, from_address: Address, to_mailbox: Mailbox) -> Message {
        Message::builder()
            .from(Mailbox::new(
                Some(FROM_DISPLAY_NAME.to_owned()),
                from_address,
            ))
            .reply_to(self.reply_to)
            .to(to_mailbox)
            .subject(self.subject)
            .singlepart(SinglePart::plain(self.body))
            .expect("From and To are single valid Mailboxes")
    }
}

#[cfg(test)]
mod tests {
    use hickory_resolver::proto::{
        op::Query,
        rr::{RecordType, rdata::MX},
    };
    use lettre::message::{Mailboxes, header};

    use super::*;

    #[test]
    fn parses_standard_and_mime_encoded_messages() {
        let raw = "From: =?UTF-8?Q?Sebasti=C3=A1n?= <JANE@B\u{00dc}CHER.DE>\r\n\
                   Subject: Hello\r\n\tWorld!\r\n\
                   MIME-Version: 1.0\r\n\
                   Content-Type: text/plain; charset=utf-8\r\n\
                   Content-Transfer-Encoding: quoted-printable\r\n\
                   \r\n\
                   Caf=C3=A9=20message\r\n";
        let parsed = Submission::parse(raw.as_bytes()).unwrap();
        assert_eq!(parsed.reply_to.name.as_deref(), Some("Sebastián"));
        assert_eq!(parsed.reply_to.email.domain(), "xn--bcher-kva.de");
        assert_eq!(parsed.subject, "Website Message: Hello World!");
        assert_eq!(parsed.body.trim_end(), "Café message");

        let email = parsed.into_message(
            super::super::default_from_address(),
            super::super::default_to_mailbox(),
        );
        let reply_to = Mailboxes::from(email.headers().get::<header::ReplyTo>().unwrap())
            .into_single()
            .unwrap();
        assert_eq!(reply_to.name.as_deref(), Some("Sebastián"));
        assert_eq!(reply_to.email.domain(), "xn--bcher-kva.de");

        let template = Submission::parse(include_bytes!("../../home/contact/message.eml")).unwrap();
        assert_eq!(template.reply_to.email.to_string(), "you@example.com");
        assert_eq!(template.subject, "Website Message");
    }

    #[test]
    fn rejects_invalid_submissions() {
        use ParseError::*;

        for sender in [
            "bot@10minutemail.com",
            "bot@sub.mailinator.com",
            "you@CO.UK",
            "you@localhost",
            "you@foo.invalid",
            "you@foo_bar.google.com",
            "you@[127.0.0.1]",
        ] {
            let msg = format!("From: <{sender}>\n\nHello!\n");
            assert_eq!(Submission::parse(msg.as_bytes()).unwrap_err(), InvalidEmail);
        }

        for raw in [
            "From: not-an-email\r\n\r\nHi\r\n",
            "From: <a@google.com>\r\nFrom: <b@google.com>\r\n\r\nHi\r\n",
            "From: <a@google.com>, <b@google.com>\r\n\r\nHi\r\n",
        ] {
            assert_eq!(Submission::parse(raw.as_bytes()).unwrap_err(), InvalidEmail);
        }
        for raw in [
            "From: =?UTF-8?Q?Jane=00Doe?= <jane@google.com>\r\n\r\nHi\r\n",
            "From: <jane@google.com>\r\nSubject: =?UTF-8?Q?Hi=1B?=\r\n\r\nHi\r\n",
        ] {
            assert_eq!(
                Submission::parse(raw.as_bytes()).unwrap_err(),
                InvalidHeader
            );
        }

        let long_hdr = "a".repeat(MAX_HEADER_CHARS + 1);
        for raw in [
            format!("From: {long_hdr} <jane@google.com>\n\nHi\n"),
            format!("From: <jane@google.com>\nSubject: {long_hdr}\n\nHi\n"),
        ] {
            assert_eq!(
                Submission::parse(raw.as_bytes()).unwrap_err(),
                HeaderTooLong
            );
        }

        let long_body = format!(
            "From: <jane@google.com>\n\n{}",
            "a".repeat(MAX_MESSAGE_BODY_BYTES + 1)
        );
        assert_eq!(
            Submission::parse(b"Date: Sun, 22 Nov 2026 12:00:00 +0000\r\n\r\nBody\r\n")
                .unwrap_err(),
            MissingFrom
        );
        assert_eq!(
            Submission::parse(b"From: Jane <jane@google.com>\n\n   \n").unwrap_err(),
            MissingBody
        );
        assert_eq!(
            Submission::parse(long_body.as_bytes()).unwrap_err(),
            BodyTooLong
        );
    }

    #[test]
    fn uses_fixed_from_display_name_and_sanitizes_reply_to_display_name() {
        let raw = "From: =?UTF-8?Q?=E2=80=AE=22Admin=22_=3Cspoof=40evil.com=3E=E2=81=A6?= <jane@google.com>\r\n\
                   Subject: Spoof test\r\n\
                   \r\n\
                   Hello\r\n";
        let parsed = Submission::parse(raw.as_bytes()).unwrap();
        assert_eq!(
            parsed.reply_to.name.as_deref(),
            Some("Admin spoof@evil.com")
        );

        let email = parsed.into_message(
            super::super::default_from_address(),
            super::super::default_to_mailbox(),
        );
        let from = Mailboxes::from(email.headers().get::<header::From>().unwrap())
            .into_single()
            .unwrap();
        assert_eq!(from.name.as_deref(), Some(FROM_DISPLAY_NAME));
        assert_eq!(from.email, super::super::default_from_address());

        let reply_to = Mailboxes::from(email.headers().get::<header::ReplyTo>().unwrap())
            .into_single()
            .unwrap();
        assert_eq!(reply_to.name.as_deref(), Some("Admin spoof@evil.com"));
        assert_eq!(reply_to.email.to_string(), "jane@google.com");

        assert_eq!(
            parse_display_name(Some("\u{202E}\u{200B}\"<>\t\\")).unwrap(),
            None
        );
    }

    #[test]
    fn rejects_null_mx_and_accepts_routable_mx() {
        let query = Query::query("example.com.".parse().unwrap(), RecordType::MX);
        let null_mx = Lookup::from_rdata(query.clone(), RData::MX(MX::new(0, Name::root())));
        assert!(!has_routable_mx(&null_mx));

        let real_mx = Lookup::from_rdata(
            query,
            RData::MX(MX::new(10, "mx.google.com.".parse().unwrap())),
        );
        assert!(has_routable_mx(&real_mx));
    }
}
