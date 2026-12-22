use adtb_testkit::certs::{Cert, Profile, always};
use sha2::{Digest, Sha256};

use super::{end_point, subject};

fn issued(subject: &[(&str, &str)]) -> Cert {
    let (not_before, not_after) = always();
    Cert::authority("adtb test authority").issue(&Profile {
        subject,
        dns: None,
        not_before,
        not_after,
    })
}

/// RFC 4514: the relative names last first, joined by commas, with `,`, `+`, `"`, `\`, `<`, `>`
/// and `;` escaped, and a leading `#` or space and a trailing space.
#[test]
fn a_subject_reads_as_its_rfc_4514_string() {
    let cases: [(&[(&str, &str)], &str); 3] = [
        (&[("CN", "app.web.internal")], "CN=app.web.internal"),
        (
            &[("O", "adtb tests"), ("OU", "web"), ("CN", "app")],
            "CN=app,OU=web,O=adtb tests",
        ),
        (
            &[("CN", "#a,b+c\"d\\e<f>g;h ")],
            r#"CN=\#a\,b\+c\"d\\e\<f\>g\;h\ "#,
        ),
    ];
    for (names, want) in cases {
        assert_eq!(
            Some(want.to_owned()),
            subject(&issued(names).der),
            "{names:?}"
        );
    }
}

/// RFC 5929: an Ed25519 certificate's signature names no hash, and SHA256 binds it.
#[test]
fn the_end_point_of_an_ed25519_certificate_is_its_sha_256() {
    let c = issued(&[("CN", "db.test")]);
    assert_eq!(Some(Sha256::digest(&c.der).to_vec()), end_point(&c.der));
    assert_eq!(None, end_point(&c.der[1..]));
}
