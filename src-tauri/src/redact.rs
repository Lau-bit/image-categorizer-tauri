//! Credential scrubbing for text on its way *out* of this machine's screenshot history.
//!
//! The OCR corpus is a transcript of everything that has been on screen, so it contains whatever
//! was on screen — API keys in a settings file, a bearer token in a devtools pane, an address in a
//! mail client. The rule settled with the user: **index raw, redact at read.**
//!
//! - The index keeps real terms, so a key stays *findable* ("which screenshot leaked this?").
//! - Every consumer-facing read — the CLI, the Tauri search commands, anything Hermes or an agent
//!   touches — goes through [`redact`] first.
//! - The app's own detail pane and an explicit `--raw` are the only paths that see the original,
//!   because a human looking at their own screenshot is not an egress event.
//!
//! Redacting at read rather than at index time is what lets this pattern list grow without a
//! rebuild: a pattern added today covers text extracted last month on the very next query.
//!
//! **Every credential in this module's tests is synthetic, and must stay that way.** The tests read
//! naturally as a place for a "real" example — the pattern list is only convincing against input
//! that looks genuine — and that is exactly how the live `visionApiKey` came to sit in
//! `removes_the_apps_own_key_shape` and be pushed to a public repo. Match the *shape* of a
//! credential; never its value. A fixture is source, and source here is published.

use regex::Regex;
use std::sync::OnceLock;

/// A named pattern and the label that replaces what it matches. The label is deliberately visible
/// (`[redacted:token]`) rather than a blank or a row of asterisks — a reader, human or model, should
/// be able to tell the difference between "nothing was there" and "something was removed here".
struct Rule {
    kind: &'static str,
    pattern: Regex,
    /// Capture group holding the part to blank. `0` means the whole match; a higher number keeps the
    /// label in place (`api_key = [redacted:assignment]`) so the surrounding line still reads.
    group: usize,
}

fn rules() -> &'static Vec<Rule> {
    static RULES: OnceLock<Vec<Rule>> = OnceLock::new();
    RULES.get_or_init(|| {
        let mut rules = Vec::new();
        let mut push = |kind: &'static str, pattern: &str, group: usize| {
            rules.push(Rule { kind, pattern: Regex::new(pattern).expect("a pattern of this file"), group });
        };

        // Provider-shaped keys. `sk-` covers the LM Studio and OpenAI-style tokens this machine
        // actually holds; the app's own `visionApiKey` is exactly this shape.
        // The same list is in high-text-viewer/lib/redact.mjs: change them together.
        push("key", r"\b(?:sk|pk|rk)[-_][A-Za-z0-9_\-]{6,}(?::[A-Za-z0-9_\-]{6,})?", 0);
        push("key", r"\bAKIA[0-9A-Z]{16}\b", 0);
        push("key", r"\bgh[pousr]_[A-Za-z0-9]{16,}|\bgithub_pat_[A-Za-z0-9_]{16,}|\bglpat-[A-Za-z0-9_\-]{16,}", 0);
        push("key", r"\bxox[baprs]-[A-Za-z0-9\-]{10,}|\bAIza[A-Za-z0-9_\-]{20,}|\b(?:hf|npm|gsk)_[A-Za-z0-9]{16,}|\bxai-[A-Za-z0-9]{16,}", 0);
        push("key", r"\b\d{8,10}:[A-Za-z0-9_\-]{30,}", 0);

        // `secret = value`, in whatever punctuation the surrounding UI used. Only the value goes. The name may
        // be part of a longer one (OPENAI_API_KEY) and either side may be quoted, as in JSON. Passwords hold any
        // sign there is, so a quoted value runs to its own quote and a bare one to the next space. An answer the
        // rules have already replaced starts with "[r" and is left alone.
        let name = r"(?i)\b[\w\-]*?(?:api[_\- ]?key|(?:access|secret|private|signing|encryption)[_\- ]?key|secret|password|passwd|passphrase|passcode|pwd|token|salasana(?:si)?)";
        let assigned = r#"["'”’`]?\s*[:=]{1,2}>?\s*"#;
        for quoted in [r#""((?:[^"\\\n]|\\.){3,})""#, r"'((?:[^'\\\n]|\\.){3,})'(?:[^\w]|$)", r"`([^`\n]{3,})`", r"[“”]([^“”\n]{3,})[“”]", r"[‘’]([^‘’\n]{3,})[‘’]"] {
            push("assignment", &format!("{name}{assigned}{quoted}"), 1);
        }
        // Behind a quoted name it is JSON, where a comma or bracket ends the value.
        push("assignment", &format!(r#"{name}["'”’`]\s*[:=]\s*([^\s,}}\[\]"'“”‘’`]{{4,}})"#), 1);
        push("assignment", r"(?i)\bpassphrase\s*[:=]\s*([a-z]{3,}(?:[ \-][a-z]{3,}){2,9})\b", 1);
        push("assignment", &format!(r#"{name}\s*[:=]{{1,2}}>?\s*["'“”‘’`]?((?:[^\s\["'“”‘’`]|\[[^r\s])\S{{2,}}[^\s,;)}}\]"'“”‘’`])"#), 1);
        // "PW:" and "pass:" are short words with other meanings, and a field on a form often has no colon: there the
        // value has to look like one, letters and digits mixed.
        let mixed = r"([^\s\d/:\[]{4,}\d\S{2,}|[^\s\d/:\[]{1,3}\d\S{4,}|\d{1,20}[A-Za-z][^\s/:]{0,40}\d\S*)";
        push("assignment", &format!(r"(?i)\b(?:pw|pass)\s*[:=]\s*{mixed}"), 1);
        push("assignment", &format!(r"(?i)\b(?:password|passwd|passphrase|passcode|salasana(?:si)?)\s+(?:(?:is|on)\s+)?{mixed}"), 1);
        push("key", r"(?i)(?:key|token|secret|avain)\b[^\w]{0,6}([0-9A-Fa-f]{8}-(?:[0-9A-Fa-f]{4}-){3}[0-9A-Fa-f]{12})", 1);
        push("url", r"(?i)[?&#](?:key|sig|signature|code|auth|session|sid)=([^&\s]{8,})", 1);
        push("url", r"://[^\s/:@]+:([^\s/@]{3,})@", 1);

        // Codes that let someone in while they last. A bare "code" only with six digits, so that error codes stay.
        push(
            "code",
            r"(?i)\b(?:backup|recovery)\s+codes?\b[^\w]{0,6}(\d{4,8}(?:[\s,\-]{1,3}\d{4,8})*|[A-Za-z]{0,5}\d[0-9A-Za-z]{0,9}-[0-9A-Za-z]{4,10}(?:[\s,]{1,3}[0-9A-Za-z]{4,10}-[0-9A-Za-z]{4,10})*)\b",
            1,
        );
        push(
            "code",
            r"(?i)\b(?:(?:verification|security|login|log-in|sign-in|one-time|confirmation|authentication|backup)\s+code|otp|pin|passcode|(?:vahvistus|turva|kirjautumis|kertakäyttö|pin-?)\s?koodi(?:si)?|tunnusluku(?:si)?)\b[^\w\n]{0,6}(?:(?:is|on)\b)?[^\w]{0,6}(\d{3}[ \-]\d{3}|\d{4,8})\b",
            1,
        );
        push("code", r"(?i)\b(?:code|koodi|koodisi)\b[^\w\n]{0,6}(?:(?:is|on)\b)?[^\w]{0,6}(\d{3}[ \-]?\d{3})\b", 1);
        push("code", r"(?i)\b(\d{3}[ \-]?\d{3})\s+(?:is your[^\n]{0,30}(?:code|koodi)|on [^\n]{0,30}koodi)", 1);

        // The words that open a wallet: 12 to 24 of three to eight letters, numbered or not. Prose has shorter words
        // in between. The label is spelled out both ways because the words themselves have to be small letters.
        let label = r"\b(?:[Rr]ecovery|RECOVERY|[Ss]eed|SEED|[Ss]ecret|SECRET|[Mm]nemonic|MNEMONIC)\s+(?:[Pp]hrase|PHRASE)\b";
        push("phrase", &format!(r"{label}[\s\S]{{0,300}}?\b(\d{{1,2}}[.):]?\s*[a-z]{{3,8}}(?:[\s,]+\d{{1,2}}[.):]?\s*[a-z]{{3,8}}){{11,23}})\b"), 1);
        push("phrase", &format!(r"{label}[\s\S]{{0,300}}?[:\n]\s*([a-z]{{3,8}}(?:[\s,]+[a-z]{{3,8}}){{11,23}})\b"), 1);

        push("token", r"(?i)\bbearer\s+([A-Za-z0-9._\-]{16,})", 1);

        // A JWT is three base64url segments; matched on its own because the generic long-run rule
        // below would only catch part of it.
        push("token", r"\beyJ[A-Za-z0-9_\-]{8,}\.[A-Za-z0-9_\-]{8,}(?:\.[A-Za-z0-9_\-]{8,})?\b", 0);

        // With its body, up to the end line, or as far as it looks like one where that is off the screen.
        push(
            "private-key",
            r"-----BEGIN[A-Z ]*PRIVATE KEY(?: BLOCK)?-----(?:[\s\S]*?-----END[A-Z ]*PRIVATE KEY(?: BLOCK)?-----|(?:\s+[A-Za-z0-9+/=]{20,})*)",
            0,
        );

        // Long undifferentiated runs: hashes, session ids, base64 blobs. The floors are high enough
        // that ordinary prose, file names and code identifiers never reach them.
        push("hex", r"\b[A-Fa-f0-9]{40,}\b", 0);
        push("blob", r"\b[A-Za-z0-9+/]{56,}={0,2}\b", 0);

        push("email", r"\b[A-Za-z0-9._%+\-]+@[A-Za-z0-9.\-]+\.[A-Za-z]{2,24}\b", 0);

        rules
    })
}

/// What a redaction pass removed, so a caller can say so instead of silently handing back
/// something shorter than what is on disk.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RedactionReport {
    pub replacements: usize,
}

impl RedactionReport {
    pub fn is_empty(&self) -> bool {
        self.replacements == 0
    }
}

/// Scrubs credential-shaped runs out of `text`. Returns the cleaned text and a count.
pub fn redact(text: &str) -> (String, RedactionReport) {
    let mut out = text.to_string();
    let mut report = RedactionReport::default();

    for rule in rules() {
        // Collected first, then applied right-to-left, so replacing one match cannot shift the byte
        // offsets of the ones still to come.
        let spans: Vec<(usize, usize)> = rule
            .pattern
            .captures_iter(&out)
            .filter_map(|captures| captures.get(rule.group).map(|m| (m.start(), m.end())))
            .collect();
        if spans.is_empty() {
            continue;
        }
        let label = format!("[redacted:{}]", rule.kind);
        for (start, end) in spans.into_iter().rev() {
            out.replace_range(start..end, &label);
            report.replacements += 1;
        }
    }

    // Account and card numbers and personal identity codes, told by their check digits.
    let mut numbers = crate::private_info::numbers(&out);
    numbers.sort_by_key(|(_, range)| std::cmp::Reverse(range.start));
    let mut before = usize::MAX;
    for (kind, range) in numbers {
        if range.end <= before {
            before = range.start;
            out.replace_range(range, &format!("[redacted:{kind}]"));
            report.replacements += 1;
        }
    }

    (out, report)
}

/// Convenience for the common case where only the text is wanted.
pub fn redact_text(text: &str) -> String {
    redact(text).0
}

/// An excerpt can lose the "password:" before a value. So the whole is cleaned first, and a word that is gone
/// from it goes from the excerpt too.
pub fn redact_part(part: &str, whole: &str) -> String {
    let clean = redact_text(whole);
    let part = redact_text(part);
    let known = |word: &str| word.contains("[redacted:") || clean.contains(word.trim_matches('…'));
    let mut out = String::with_capacity(part.len());
    for piece in part.split_inclusive(char::is_whitespace) {
        let word = piece.trim_end();
        if word.is_empty() || known(word) {
            out.push_str(piece);
        } else {
            out.push_str("[redacted]");
            out.push_str(&piece[word.len()..]);
        }
    }
    out
}

/// For a screen that is known to show credentials: whatever looks like one goes, label or not. Too blunt for the
/// rest of the library, where it would take product names and dates.
pub fn redact_strictly(text: &str) -> String {
    static CODE: OnceLock<Regex> = OnceLock::new();
    let code = CODE.get_or_init(|| Regex::new(r"\b\d{3}[ \-]\d{3}\b|\b\d{4,}\b").expect("a pattern of this file"));
    static LABEL: OnceLock<Regex> = OnceLock::new();
    let label = LABEL.get_or_init(|| Regex::new(r"\[redacted:[a-z\-]+\]").expect("a pattern of this file"));
    let looks_made = |word: &str| {
        // What stands beside a piece that is gone already may be the rest of it.
        let word = label.replace_all(word, "");
        let has = |kind: fn(&char) -> bool| word.chars().any(|letter| kind(&letter));
        let (lower, upper, digit) = (has(|c| c.is_lowercase()), has(|c| c.is_uppercase()), has(char::is_ascii_digit));
        word.chars().count() >= 8 && digit && (lower || upper)
    };
    let clean = redact_text(text);
    let clean = code.replace_all(&clean, "[redacted:code]");
    clean
        .split_inclusive(char::is_whitespace)
        .map(|piece| {
            let word = piece.trim_end();
            if looks_made(word) { format!("[redacted]{}", &piece[word.len()..]) } else { piece.to_string() }
        })
        .collect()
}

/// Words that stood on a screen, without the ones that may be a piece of a credential: a word taken out of its
/// line has nothing around it that a rule could go by, and a random string is just what ranks as a keyword.
pub fn plain_words(words: &[String]) -> Vec<String> {
    let suspicious = |word: &str| {
        let digits = word.chars().filter(char::is_ascii_digit).count();
        let letters = word.chars().filter(|letter| letter.is_alphabetic()).count();
        (letters == 0 && digits >= 6) || (word.chars().count() >= 10 && digits >= 2 && letters >= 2) || word.chars().count() >= 32
    };
    words.iter().filter(|word| !word.split_whitespace().any(suspicious)).map(|word| redact_text(word)).collect()
}

/// [`plain_words`] for words of one image whose text is known: without those that are gone from its redacted text.
/// A password of eight letters looks like a word, and only the text says what it was.
pub fn plain_words_in(terms: &[String], redacted_text: &str) -> Vec<String> {
    let text = redacted_text.to_lowercase();
    let still_there = |term: &String| term.to_lowercase().split_whitespace().all(|word| text.contains(word));
    plain_words(&terms.iter().filter(|term| still_there(term)).cloned().collect::<Vec<_>>())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removes_the_apps_own_key_shape() {
        // A synthetic stand-in built to the shape LM Studio issues (`sk-lm-<id>:<secret>`), which
        // is the shape this app's own `visionApiKey` has. It must stay synthetic: a real key used
        // as a fixture here is a real key published to this repo, and one was — see the note at the
        // top of the module. Never paste a live value in to make the assertion more convincing.
        let (out, report) = redact("visionApiKey: sk-lm-EXAMPLE1:NOTAREALKEY000000 done");
        assert!(!out.contains("NOTAREALKEY000000"), "{out}");
        assert!(out.contains("done"), "surrounding text must survive: {out}");
        assert!(!report.is_empty());
    }

    #[test]
    fn keeps_the_label_and_drops_only_the_value() {
        let out = redact_text("password = hunter2hunter2");
        assert!(out.starts_with("password ="), "the line must stay readable: {out}");
        assert!(!out.contains("hunter2hunter2"));
    }

    #[test]
    fn scrubs_bearer_tokens_and_jwts() {
        let out = redact_text("Authorization: Bearer abcdefghijklmnopqrstuvwxyz012345");
        assert!(!out.contains("abcdefghijklmnopqrstuvwxyz012345"), "{out}");
        let jwt = redact_text("eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N");
        assert!(jwt.contains("[redacted:"), "{jwt}");
    }

    #[test]
    fn leaves_ordinary_screenshot_prose_alone() {
        // This is the failure mode that matters: over-redaction makes the whole corpus useless.
        let text = "vault-search serves 127.0.0.1:5278 with /api/search?q=&k=&format=text · warm start 148 ms";
        assert_eq!(redact_text(text), text);
    }

    #[test]
    fn leaves_identifiers_and_hashes_shorter_than_the_floor() {
        // Content hashes in this app are 16 hex chars and are the primary key everywhere — they
        // must never be scrubbed, or every result would come back unusable.
        let text = "hash 305549d0aaceb3ad group 369441f8e7f00db4";
        assert_eq!(redact_text(text), text);
    }

    #[test]
    fn redacts_email_addresses() {
        let out = redact_text("mail from someone@example.com about the build");
        assert!(!out.contains("someone@example.com"), "{out}");
        assert!(out.contains("about the build"));
    }

    #[test]
    fn removes_account_and_identity_numbers() {
        let out = redact_text("tili FI21 1234 5600 0007 85, kortti 4111 1111 1111 1111, 131052-308T ok");
        assert_eq!(out, "tili [redacted:banking], kortti [redacted:banking], [redacted:identity] ok");
    }

    #[test]
    fn removes_credentials_however_the_screen_wrote_them() {
        // Made up. Kept in step with high-text-viewer/test/redact.test.mjs.
        for text in [
            "OPENAI_API_KEY=Example0Value9",
            "\"password\": \"Example0Value9\"",
            "apiKey: 'Example0Value9'",
            "Salasana: Example0Value9",
            "https://user:Example0Value9@host/x",
            "https://host/x?key=Example0Value9&a=1",
            "sk_live_Example0Value9",
            "Password:\nExample0Value9",
        ] {
            assert!(!redact_text(text).contains("Example0Value9"), "{text} -> {}", redact_text(text));
        }
        assert_eq!(redact_text("License key 01234567-1111-2222-3333-444455556666"), "License key [redacted:key]");
        assert_eq!(redact_text("session 01234567-1111-2222-3333-444455556666"), "session 01234567-1111-2222-3333-444455556666");
        for text in ["Your code is 481 516", "Enter code: 481516", "vahvistuskoodi 481516", "Security code\n481516", "481516 is your Example code", "PIN 4815"] {
            let out = redact_text(text);
            assert!(out.contains("[redacted:code]") && !out.contains("4815"), "{text} -> {out}");
        }
        for text in ["os error 5", "exit code 143", "error code 10054", "max_tokens: 3000", "code city 2026", "port 5702", "the token was rejected", "pinned 4815 images"] {
            assert_eq!(redact_text(text), text);
        }
    }

    #[test]
    fn an_excerpt_cannot_lose_the_label_and_keep_the_value() {
        let whole = "Server settings\nPassword: Correcthorse\nPort 5702 is open";
        assert_eq!(redact_part("…Correcthorse\nPort 5702 is…", whole), "[redacted]\nPort 5702 is…");
        assert_eq!(redact_part("Port 5702", whole), "Port 5702");
    }

    #[test]
    fn a_screen_known_to_show_credentials_loses_everything_that_looks_like_one() {
        assert_eq!(redact_strictly("Sign in\nX_ab9cdEfGH\n481516 or 481 516 for Example"), "Sign in\n[redacted]\n[redacted:code] or [redacted:code] for Example");
    }

    #[test]
    fn keywords_lose_what_may_be_a_piece_of_a_key() {
        let words = ["webview2", "481516", "a8f3kd02mslq", "tauri", "gpt-5.6"].map(String::from);
        assert_eq!(plain_words(&words), ["webview2", "tauri", "gpt-5.6"]);
    }

    #[test]
    fn a_password_goes_whole_whatever_signs_are_in_it() {
        // Made up, all of them.
        for (text, clean) in [
            ("password: Ab,cdEfgh123", "password: [redacted:assignment]"),
            ("Password: P@ss;Xk29dLmQ", "Password: [redacted:assignment]"),
            ("password: ab{cdEfgh1", "password: [redacted:assignment]"),
            ("password=[a]bcdefgh1", "password=[redacted:assignment]"),
            ("client_secret: ab'cd12345xyz", "client_secret: [redacted:assignment]"),
            ("Password: \"my pass phrase 1\"", "Password: \"[redacted:assignment]\""),
            ("password := 'it, is; long'", "password := '[redacted:assignment]'"),
            ("Passphrase: correct horse battery staple", "Passphrase: [redacted:assignment]"),
            // What follows it stays readable.
            ("password: hunter2, user: bob", "password: [redacted:assignment], user: bob"),
            ("login(password=hunter2) failed", "login(password=[redacted:assignment]) failed"),
            (r#"{"password":"x,y","user":"bob"}"#, r#"{"password":"[redacted:assignment]","user":"bob"}"#),
            (r#"{"token":12345678,"count":2}"#, r#"{"token":[redacted:assignment],"count":2}"#),
            (r#"{"secret":"a\"b,c","n":1}"#, r#"{"secret":"[redacted:assignment]","n":1}"#),
        ] {
            assert_eq!(redact_text(text), clean);
            assert_eq!(redact_text(clean), clean, "a second pass must not chew its own labels");
        }
    }

    #[test]
    fn a_password_without_a_colon_or_behind_a_short_name_is_told_by_its_look() {
        for text in ["Password\nkissa1234", "Your password is Kissa1234", "Salasana\nkissa1234", "Password 12kissa34", "PW: kissa1234", "user / pass: kissa1234"] {
            let out = redact_text(text);
            assert!(out.ends_with("[redacted:assignment]"), "{text} -> {out}");
        }
    }

    #[test]
    fn a_private_key_goes_with_its_body() {
        let line = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC".repeat(2);
        let key = format!("-----BEGIN RSA PRIVATE KEY-----\n{line}\n{}\nshortEnd12==\n-----END RSA PRIVATE KEY-----", &line[..30]);
        assert_eq!(redact_text(&format!("before\n{key}\nafter")), "before\n[redacted:private-key]\nafter");
        let cut = format!("-----BEGIN PRIVATE KEY-----\n{}\nStatus bar", &line[..40]);
        assert_eq!(redact_text(&cut), "[redacted:private-key]\nStatus bar");
        let code = "if text.startswith(\"-----BEGIN PRIVATE KEY-----\"): return load(text)";
        assert!(redact_text(code).ends_with("\"): return load(text)"));
    }

    #[test]
    fn a_recovery_phrase_and_a_list_of_backup_codes_go() {
        let words = ["abandon", "ability", "able", "about", "above", "absent", "absorb", "abstract", "absurd", "abuse", "access", "accident"];
        let numbered: Vec<String> = words.iter().enumerate().map(|(at, word)| format!("{}. {word}", at + 1)).collect();
        for list in [words.join(" "), words.join("\n"), numbered.join("\n"), numbered.join(" ")] {
            for label in ["Recovery phrase:", "Seed phrase\n", "Your Secret Recovery Phrase\nWrite down these 12 words in order and keep them safe.\n"] {
                let out = redact_text(&format!("{label} {list}\nContinue"));
                assert!(out.contains("[redacted:phrase]\nContinue") && !out.contains("ability"), "{out}");
            }
        }
        assert_eq!(redact_text("Backup codes\n1234 5678\n8765 4321\nDone"), "Backup codes\n[redacted:code]\nDone");
        assert_eq!(redact_text("Recovery codes\na1b2c-3d4e5\nqwert-yuiop\nDone"), "Recovery codes\n[redacted:code]\nDone");
    }

    /// Sentences about these very things, which hold none.
    #[test]
    fn talk_about_passwords_and_codes_stays() {
        for text in [
            "Forgot your password? Reset password by email.",
            "The password must have 8 characters, a number and a sign.",
            "Your password is too short. Use a password manager.",
            "password protected pages and OAuth2 tokens are not indexed",
            "Password OAuth2 login is off",
            "Salasana on liian lyhyt",
            "First pass: 40 images, second pass: none",
            "Tests pass: 1200 of 1200",
            "Never share your recovery phrase with anyone. Whoever has it can take everything you own, and nobody can give it back.",
            "Your seed phrase\nis a list of twelve words that lets you open the wallet on a new phone.",
            "Keep your backup codes in a safe place. Recovery codes are shown once.",
            "120 000 on GitHub, source code here",
            "The secret of good coffee is fresh beans; the token gesture did not help.",
        ] {
            assert_eq!(redact_text(text), text);
        }
    }

    #[test]
    fn the_rest_of_a_password_beside_a_label_goes_on_a_strict_screen() {
        assert_eq!(redact_strictly("key [redacted:key];Xk29dLmQ and [redacted:code]."), "key [redacted] and [redacted:code].");
    }

    #[test]
    fn a_keyword_that_the_text_no_longer_shows_goes() {
        let text = redact_text("Login\nPassword: hunter22\nWebview2 on port 5702");
        let terms = ["hunter22", "webview2", "login"].map(String::from);
        assert_eq!(plain_words_in(&terms, &text), ["webview2", "login"]);
    }

    #[test]
    fn is_idempotent() {
        let once = redact_text("token: abcd1234efgh5678ijkl");
        assert_eq!(redact_text(&once), once, "a second pass must not chew its own labels");
    }
}
