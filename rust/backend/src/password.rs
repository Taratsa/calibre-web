//! Werkzeug's password hashes, verified byte for byte: `cps` stores `scrypt:<n>:<r>:<p>$<salt>$<hex>` (scrypt is
//! werkzeug 3's default) with the legacy `pbkdf2:<hash>:<iterations>$…` form still accepted. The digest is
//! `hashlib.scrypt(password, salt=salt, n=n, r=r, p=p, maxmem=132*n*r*p)` hex-encoded, and `hashlib.pbkdf2_hmac`,
//! so a stored hash produced by Flask verifies here without ever re-hashing the other way.

/// The number of bytes `hashlib.scrypt`/`hashlib.pbkdf2_hmac` derive by default (dklen).
const DIGEST_BYTES: usize = 64;

/// Any password whose hash cannot be parsed is refused here and logged; a user must then be given a new password
/// through the admin UI rather than being let in on a guess.
pub fn verify(stored: &str, password: &str) -> bool {
    let mut parts = stored.split('$');
    let (Some(method), Some(salt), Some(expected)) = (parts.next(), parts.next(), parts.next())
    else {
        tracing::error!("stored password hash is not in werkzeug's `method$salt$hash` form");
        return false;
    };
    if parts.next().is_some() {
        tracing::error!("stored password hash has extra `$` fields");
        return false;
    }
    let expected = expected.to_ascii_lowercase();
    if expected.is_empty()
        || expected.len() % 2 != 0
        || expected.len() > DIGEST_BYTES * 2
        || !expected.bytes().all(|b| b.is_ascii_hexdigit())
    {
        tracing::error!("stored password hash has an unexpected digest length");
        return false;
    }
    let Some(actual) = derive(method, salt, password) else {
        return false;
    };
    // Constant time over equal-length lower-case hex; a different length is a mismatch.
    if actual.len() != expected.len() {
        return false;
    }
    let mut difference = 0u8;
    for (left, right) in actual.as_bytes().iter().zip(expected.as_bytes()) {
        difference |= left ^ right;
    }
    difference == 0
}

/// werkzeug's `SALT_CHARS`.
const SALT_CHARS: &[u8; 62] = b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789";

/// `generate_password_hash(password)` with werkzeug 3's defaults: `scrypt:32768:8:1$<16 salt chars>$<128 hex>`. Flask
/// verifies it with `check_password_hash`, and `verify` above reads it back.
pub fn generate(password: &str) -> String {
    let mut salt = String::with_capacity(16);
    while salt.len() < 16 {
        // Rejection sampling: 248 = 4 * 62, so a byte below 248 is uniform over the alphabet.
        let byte = crate::random::bytes::<1>()[0];
        if byte < 248 {
            salt.push(char::from(SALT_CHARS[usize::from(byte) % SALT_CHARS.len()]));
        }
    }
    let digest = derive("scrypt:32768:8:1", &salt, password)
        .expect("the default scrypt parameters are valid");
    format!("scrypt:32768:8:1${salt}${digest}")
}

/// `helper.generate_random_password(min_length)`: one lower-case, one upper-case, one digit and one special character,
/// then `max(8, min_length) - 4` more from the full alphabet, shuffled. Uniform picks (rejection sampling) where the
/// Python uses `byte % len`, which is biased; the character classes and the length are the same.
pub fn generate_random(min_length: usize) -> String {
    const LOWER: &[u8] = b"abcdefghijklmnopqrstuvwxyz";
    const UPPER: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    const DIGIT: &[u8] = b"0123456789";
    const SPECIAL: &[u8] = b"!@#$%&*()?";
    const ALL: &[u8] = b"abcdefghijklmnopqrstuvwxyz01234567890ABCDEFGHIJKLMNOPQRSTUVWXYZ!@#$%&*()?";
    fn pick(set: &[u8]) -> u8 {
        let limit = 256 - (256 % set.len());
        loop {
            let byte = usize::from(crate::random::bytes::<1>()[0]);
            if byte < limit {
                return set[byte % set.len()];
            }
        }
    }
    let mut out: Vec<u8> = vec![pick(LOWER), pick(UPPER), pick(DIGIT), pick(SPECIAL)];
    out.extend((0..min_length.max(8) - 4).map(|_| pick(ALL)));
    // Fisher-Yates with the same uniform source.
    for i in (1..out.len()).rev() {
        let limit = 256 - (256 % (i + 1));
        let j = loop {
            let byte = usize::from(crate::random::bytes::<1>()[0]);
            if byte < limit {
                break byte % (i + 1);
            }
        };
        out.swap(i, j);
    }
    String::from_utf8(out).expect("ASCII only")
}

/// The rules of `config_password_policy` (`helper.valid_password`). A `None` policy accepts anything.
#[derive(Debug, Clone, Default)]
pub struct Policy {
    pub enabled: bool,
    pub min_length: usize,
    pub number: bool,
    pub lower: bool,
    pub upper: bool,
    pub character: bool,
    pub special: bool,
}

impl Policy {
    /// `true` when `password` complies. The Python builds one regex of look-aheads; each is one test here:
    /// `^(?=.{min,}$)` counts characters (a newline never matches `.`, so a password with one fails the length test
    /// like it does in Python), `\d` is any Unicode decimal digit, `\p{Ll}`/`\p{Lu}` lower/upper case letters,
    /// `\p{Letter}` any letter and the special class is "not a letter, whitespace or ASCII digit".
    pub fn accepts(&self, password: &str) -> bool {
        if !self.enabled {
            return true;
        }
        if self.min_length > 0
            && (password.chars().count() < self.min_length || password.contains('\n'))
        {
            return false;
        }
        (!self.number || password.chars().any(unicode_digit))
            && (!self.lower || password.chars().any(char::is_lowercase))
            && (!self.upper || password.chars().any(char::is_uppercase))
            && (!self.character || password.chars().any(char::is_alphabetic))
            && (!self.special
                || password
                    .chars()
                    .any(|c| !c.is_alphabetic() && !c.is_whitespace() && !c.is_ascii_digit()))
    }
}

/// Unicode decimal digits (`Nd`), which `\d` matches in the `regex` module the Flask side uses.
fn unicode_digit(c: char) -> bool {
    static DIGIT: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"^\p{Nd}$").expect("a valid pattern"));
    DIGIT.is_match(c.encode_utf8(&mut [0; 4]))
}

/// `method` is `scrypt[:n:r:p]` or `pbkdf2[:hash[:iterations]]`, as werkzeug writes it.
fn derive(method: &str, salt: &str, password: &str) -> Option<String> {
    let (name, arguments) = method.split_once(':').map_or((method, ""), |(n, a)| (n, a));
    match name {
        "scrypt" => {
            // werkzeug's argument is `n`, the CPU/memory cost itself (default 2**15), not its log2.
            let (log_n, r, p) = match arguments {
                "" => (15u8, 8u32, 1u32),
                _ => {
                    let mut values = arguments.split(':');
                    let n = values.next()?.parse::<u32>().ok()?;
                    let r = values.next()?.parse::<u32>().ok()?;
                    let p = values.next()?.parse::<u32>().ok()?;
                    (u8::try_from(n.checked_ilog2()?).ok()?, r, p)
                }
            };
            let params = scrypt::Params::new(log_n, r, p).ok()?;
            let mut digest = [0u8; DIGEST_BYTES];
            scrypt::scrypt(password.as_bytes(), salt.as_bytes(), &params, &mut digest).ok()?;
            Some(hex::encode(digest))
        }
        "pbkdf2" => {
            let (hash_name, iterations) = match arguments {
                "" => ("sha256", 1_000_000u32),
                _ => match arguments.split_once(':') {
                    Some((hash_name, iterations)) => (hash_name, iterations.parse::<u32>().ok()?),
                    None => (arguments, 1_000_000u32),
                },
            };
            // `hashlib.pbkdf2_hmac` defaults to the hash's own digest size (32 for sha256, not 64).
            let mut digest = vec![
                0u8;
                match hash_name {
                    "sha1" => 20,
                    "sha512" => 64,
                    _ => 32,
                }
            ];
            match hash_name {
                "sha256" => pbkdf2::pbkdf2_hmac::<sha2::Sha256>(
                    password.as_bytes(),
                    salt.as_bytes(),
                    iterations,
                    &mut digest,
                ),
                "sha1" => pbkdf2::pbkdf2_hmac::<sha1::Sha1>(
                    password.as_bytes(),
                    salt.as_bytes(),
                    iterations,
                    &mut digest,
                ),
                "sha512" => pbkdf2::pbkdf2_hmac::<sha2::Sha512>(
                    password.as_bytes(),
                    salt.as_bytes(),
                    iterations,
                    &mut digest,
                ),
                other => {
                    tracing::error!("unsupported pbkdf2 hash {other}");
                    return None;
                }
            }
            Some(hex::encode(digest))
        }
        other => {
            tracing::error!("unsupported password hash method {other}");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::verify;

    /// Generated by `werkzeug.security.generate_password_hash("correct horse")` in the app image.
    const STORED: &str = "scrypt:32768:8:1$1yLzFeV2rbxMEaDC$948a24aa72cd2c4e8a079a0417a5140870e49c11175916e081f85da20862a206b2b8a881e821aa50c92e5d6405bdd39939e36c2ee9463a9f93cf6a8e474d0180";

    #[test]
    fn verifies_a_werkzeug_scrypt_hash() {
        assert!(verify(STORED, "correct horse"));
        assert!(!verify(STORED, "correct horse "));
        assert!(!verify(STORED, ""));
    }

    #[test]
    fn a_generated_hash_has_werkzeugs_shape_and_verifies() {
        let hash = super::generate("Correct horse 9!");
        let parts: Vec<&str> = hash.split('$').collect();
        assert_eq!(parts[0], "scrypt:32768:8:1");
        assert_eq!(parts[1].len(), 16);
        assert!(parts[1].bytes().all(|b| b.is_ascii_alphanumeric()));
        assert_eq!(parts[2].len(), 128);
        assert!(verify(&hash, "Correct horse 9!"));
        assert!(!verify(&hash, "Correct horse 9"));
        assert_ne!(
            hash,
            super::generate("Correct horse 9!"),
            "a fresh salt each time"
        );
    }

    #[test]
    fn the_policy_follows_the_python_regex() {
        let policy = super::Policy {
            enabled: true,
            min_length: 8,
            number: true,
            lower: true,
            upper: true,
            character: false,
            special: true,
        };
        assert!(policy.accepts("Abcdef1!"));
        assert!(!policy.accepts("Abcde1!"), "too short");
        assert!(!policy.accepts("abcdef1!"), "no upper case");
        assert!(!policy.accepts("ABCDEF1!"), "no lower case");
        assert!(!policy.accepts("Abcdefg!"), "no digit");
        assert!(!policy.accepts("Abcdefg1"), "no special character");
        assert!(
            policy.accepts("Ab\u{0663}defg!"),
            "an Arabic-Indic digit is \\d"
        );
        assert!(!policy.accepts("Abcd 1 2"), "a space is not special");
        assert!(
            super::Policy::default().accepts(""),
            "a disabled policy accepts anything"
        );
    }

    #[test]
    fn a_random_password_has_every_class_and_the_asked_length() {
        for wanted in [0usize, 8, 12, 30] {
            let text = super::generate_random(wanted);
            assert_eq!(text.chars().count(), wanted.max(8), "length for {wanted}");
            assert!(text.chars().any(|c| c.is_ascii_lowercase()));
            assert!(text.chars().any(|c| c.is_ascii_uppercase()));
            assert!(text.chars().any(|c| c.is_ascii_digit()));
            assert!(text.chars().any(|c| "!@#$%&*()?".contains(c)));
        }
        assert_ne!(super::generate_random(16), super::generate_random(16));
    }

    #[test]
    fn refuses_malformed_hashes() {
        for bad in [
            "",
            "scrypt",
            "scrypt$x$y",
            "argon2id$s$h",
            "scrypt:32768:8:1$s$zz",
        ] {
            assert!(!verify(bad, "anything"), "{bad}");
        }
    }

    /// `werkzeug.security.generate_password_hash("rahasia", "pbkdf2:sha256:600000")` in the app image.
    #[test]
    fn verifies_a_werkzeug_pbkdf2_hash() {
        let stored = "pbkdf2:sha256:600000$1IAjuDod2iccafFy$f07f11c4bb28bbc1662fc7f0cfaf2dcca6ecbf718d1019355ea0f42b5f566f09";
        assert!(verify(stored, "rahasia"));
        assert!(!verify(stored, "rahasia2"));
    }
}
