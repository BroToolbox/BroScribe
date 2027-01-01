//! A small local spelling preview, never a document excerpt. The caller
//! has already enforced the byte limit and rejected protected fields.

const MAX_TERMS: usize = 8;
const MAX_LEN: usize = 32;

pub(super) fn extract(text: &str) -> Vec<String> {
    // Look beyond the output limit. A value can precede its label in a
    // flattened accessibility tree or follow it on the next line.
    if sensitive(text) {
        return Vec::new();
    }
    let mut terms = Vec::new();
    for token in text.split_whitespace() {
        // Do not mine substrings inside URLs, paths, assignments or mail.
        let word = token
            .trim_start_matches(['(', '[', '"', '\'', '`'])
            .trim_end_matches([')', ']', '"', '\'', '`', ',', '.', ';', ':']);
        if candidate(word) && !terms.iter().any(|term| term == word) {
            terms.push(word.to_owned());
            if terms.len() == MAX_TERMS {
                break;
            }
        }
    }
    terms
}

pub(super) fn sensitive(text: &str) -> bool {
    if text.contains('=') || text.chars().any(|c| c.is_control() && !c.is_whitespace()) {
        return true;
    }
    let lower = text.to_lowercase();
    // Recognize labels such as API_KEY, apiKey and "API key" across
    // punctuation and line breaks. Err on the side of an empty preview.
    // Fold accents in the supported labels only. Decomposed accents
    // already disappear when dropping non-alphanumeric characters.
    let compact: String = lower
        .chars()
        .filter(|c| c.is_alphanumeric())
        .map(|c| match c {
            'ó' => 'o',
            'ã' => 'a',
            'ç' => 'c',
            'é' | 'è' => 'e',
            other => other,
        })
        .collect();
    [
        "password",
        "passwd",
        "passphrase",
        "passcode",
        "passkey",
        "senha",
        "motdepasse",
        "motsdepasse",
        "secret",
        "segredo",
        "token",
        "bearer",
        "authorization",
        "cookie",
        "credential",
        "apikey",
        "accesskey",
        "privatekey",
        "clientid",
        "recoverycode",
        "backupcode",
        "securitycode",
        "codigodeseguranca",
        "codigosdeseguranca",
        "codedesecurite",
        "codesdesecurite",
        "codigoderecuperacao",
        "codigosderecuperacao",
        "codigodebackup",
        "codigosdebackup",
        "codedesecours",
        "codesdesecours",
        "codederecuperation",
        "codesderecuperation",
        "accesscode",
        "codigodeacesso",
        "codigosdeacesso",
        "codedacces",
        "codesdacces",
        "verificationcode",
        "codigodeverificacao",
        "codigosdeverificacao",
        "codedeverification",
        "codesdeverification",
        "onetimecode",
    ]
    .iter()
    .any(|label| compact.contains(label))
        || lower.split(|c: char| !c.is_alphanumeric()).any(|word| {
            matches!(
                word,
                "otp"
                    | "totp"
                    | "pin"
                    | "pwd"
                    | "cvv"
                    | "2fa"
                    | "mfa"
                    | "key"
                    | "keys"
                    | "chave"
                    | "chaves"
                    | "clé"
                    | "clés"
                    | "cle"
                    | "cles"
                    // Across word boundaries this also matches “projeto novo”.
                    | "jeton"
                    | "jetons"
                    | "auth"
            )
        })
}

// Favor false negatives. Accept a few recognizable identifier shapes,
// without scoring ordinary prose or arbitrary mixed-case strings.
fn candidate(word: &str) -> bool {
    if !(2..=MAX_LEN).contains(&word.len()) || !word.is_ascii() {
        return false;
    }
    if let Some((project, number)) = word.split_once('-') {
        return acronym(project)
            && (1..=5).contains(&number.len())
            && number.bytes().all(|b| b.is_ascii_digit());
    }
    if let Some(field) = word.strip_suffix("__c") {
        return field.split('_').all(|part| title(part) || acronym(part));
    }
    if acronym(word) {
        return true;
    }
    // Require a genuine case boundary and at least two letters per
    // component, e.g. BroScribe, getUserName or OpenAPI.
    let mut count = 0;
    let mut rest = word;
    while !rest.is_empty() {
        let end = rest[1..]
            .find(|c: char| c.is_ascii_uppercase())
            .map_or(rest.len(), |i| i + 1);
        let (part, next) = rest.split_at(end);
        if count > 0 && acronym(rest) {
            return count < 4;
        }
        if !(title(part)
            || count == 0 && part.len() >= 2 && part.bytes().all(|b| b.is_ascii_lowercase()))
        {
            return false;
        }
        count += 1;
        rest = next;
    }
    (2..=4).contains(&count)
}

pub(super) fn acronym(s: &str) -> bool {
    (2..=6).contains(&s.len())
        && s.bytes().all(|b| b.is_ascii_uppercase())
        && !(s.len() == 6 && s.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn title(s: &str) -> bool {
    s.len() >= 3
        && s.as_bytes()[0].is_ascii_uppercase()
        && s[1..].bytes().all(|b| b.is_ascii_lowercase())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_distinct_whole_identifiers_in_reading_order() {
        assert_eq!(
            extract("O projeto novo usa BroScribe e API"),
            ["BroScribe", "API"]
        );
        assert_eq!(
            extract(
                "Revisar (BroScribe), API e BUG-42. API\nCustomer_Status__c getUserName OpenAPI"
            ),
            [
                "BroScribe",
                "API",
                "BUG-42",
                "Customer_Status__c",
                "getUserName",
                "OpenAPI"
            ]
        );
        assert!(
            extract(
                "plain Words à côté Foo@API.io https://example/BroScribe /API X.Y.Z \
            API:BroScribe ./.local/API .API $API #API SKU-123456 ABCDEF ABCDEFG\n\
            ÀAPI 🔑API AAA_BBB 12abZ VXkCqRaU AbCdEfGhIjKl Mn3D"
            )
            .is_empty()
        );
    }

    #[test]
    fn cap_and_late_labels_apply_to_the_entire_selection() {
        let sample = "API CLI GPUI SQL RPC HTTP CSS XML JSON";
        assert_eq!(
            extract(sample),
            ["API", "CLI", "GPUI", "SQL", "RPC", "HTTP", "CSS", "XML"]
        );
        let boundary = format!("{}Tool", "a".repeat(28));
        assert_eq!(extract(&boundary), [boundary.as_str()]);
        assert!(extract(&format!("a{boundary}")).is_empty());
        for label in [
            "Password:",
            "SENHA",
            "Chave:",
            "Chaves de acesso",
            "Clés API",
            "cle\u{301}",
            "MFA",
            "backup codes",
            "security code",
            "código de segurança",
            "Códigos de segurança",
            "Códigos de backup",
            "Código de recuperação",
            "codigos de verificacao",
            "code de sécurité",
            "Codes de sécurité",
            "Codes de secours",
            "Codes de récupération",
            "mots de passe",
            "Passkey",
            "code de verification",
            "códigos de acesso",
            "Código de acesso",
            "Segredo",
            "code d’accès",
            "codes d'acce\u{300}s",
            "Jeton",
            "Jetons",
            "mot de passe",
            "OTP",
            "API_KEY",
            "accessToken",
            "Authorization: Bearer",
            "PRIVATE KEY",
            "clientSecret",
            "x =",
            "pwd",
            "PIN",
            "\0",
        ] {
            assert!(
                extract(&format!("{sample}\n{label}\nBroScribe")).is_empty(),
                "{label}"
            );
        }
    }
}
