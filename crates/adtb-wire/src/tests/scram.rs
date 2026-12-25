use super::{base64, prove, unbase64};
use crate::scram::Proved;

/// The test vectors of RFC 4648 section 10.
#[test]
fn base64_writes_and_reads_the_rfc_4648_vectors() {
    let vectors = [
        ("", ""),
        ("f", "Zg=="),
        ("fo", "Zm8="),
        ("foo", "Zm9v"),
        ("foob", "Zm9vYg=="),
        ("fooba", "Zm9vYmE="),
        ("foobar", "Zm9vYmFy"),
    ];
    for (plain, coded) in vectors {
        assert_eq!(coded, base64(plain.as_bytes()), "{plain:?}");
        assert_eq!(
            Some(plain.as_bytes().to_vec()),
            unbase64(coded),
            "{coded:?}"
        );
    }
    for bad in ["Zg=", "Zh==", "Z===", "Zm9v====", "Zg==Zm8=", "Zm9*"] {
        assert_eq!(None, unbase64(bad), "{bad:?}");
    }
}

/// The exchange of RFC 7677 section 3: user `user`, password `pencil`.
#[test]
fn a_proof_and_server_signature_match_the_rfc_7677_exchange() {
    let nonce = "rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
    let auth = format!(
        "n=user,r=rOprNGfwEbeRWgbNEkqO,r={nonce},s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096,c=biws,r={nonce}"
    );
    let salt = unbase64("W22ZaJ0SNY7soEsUEjb6gQ==").expect("the salt");
    let Proved { proof, signature } = prove("pencil", &salt, 4096, auth.as_bytes());
    assert_eq!(
        (
            "dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=".to_owned(),
            "6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=".to_owned()
        ),
        (base64(&proof), base64(&signature))
    );
}

/// An exchange over `channel` as the client sees it and `seen` as the server does, proving
/// `password` against the verifier of `pencil`.
fn exchange(password: &str, channel: &[u8], seen: &[u8]) -> Result<(), super::Failure> {
    let verifier = super::Verifier::new("pencil", b"salt of sixteen!", 4096);
    let (mut client, first) = super::Client::first(&[7; super::NONCE], true);
    let server = super::Server::challenge(&first, verifier, &[9; super::NONCE], true)?;
    let last = client.last(password, server.server_first(), channel)?;
    let server_final = server.finish(&last, seen)?;
    client.verify(&server_final)
}

#[test]
fn an_exchange_proves_the_password_only_over_the_channel_both_sides_bind() {
    assert_eq!(Ok(()), exchange("pencil", b"end point", b"end point"));
    assert_eq!(
        Err(super::Failure::Binding),
        exchange("pencil", b"end point", b"other end point")
    );
    assert_eq!(
        Err(super::Failure::Proof),
        exchange("pencil!", b"end point", b"end point")
    );
}

/// RFC 7677's least count of 4096 to a client's bound of 1000000: the client refuses a challenge
/// outside them before it derives anything.
#[test]
fn a_client_answers_only_an_iteration_count_from_4096_to_1000000() {
    let cases = [
        (0, false),
        (4095, false),
        (4096, true),
        (1_000_000, true),
        (1_000_001, false),
        (u32::MAX, false),
    ];
    for (count, answered) in cases {
        let (mut client, _) = super::Client::first(&[7; super::NONCE], false);
        let challenge = format!(
            "r={}server,s={},i={count}",
            base64(&[7; super::NONCE]),
            base64(b"salt of sixteen!")
        );
        let got = client.last("pencil", challenge.as_bytes(), b"");
        let want = if answered {
            Ok(())
        } else {
            Err(super::Failure::Iterations)
        };
        assert_eq!(want, got.map(|_| ()), "i={count}");
    }
}
