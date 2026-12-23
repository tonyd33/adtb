//! The certificates an end-to-end test of a client serves and presents, made anew by each export.

use std::fs;
use std::path::Path;

use adtb_testkit::certs::{Cert, Profile, always, pem};

/// The directory of the certificates under the directory of the traces.
const DIR: &str = "tls";

/// Write under `traces` the authority's certificate `ca.pem`, and the certificate and key it
/// issues to the server `127.0.0.1` and to a client of the subject `CN=client`, each
/// `NAME.pem` and `NAME.key`.
pub(crate) fn written(traces: &Path) -> Result<(), String> {
    let dir = traces.join(DIR);
    fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let write = |name: &str, text: String| {
        let path = dir.join(name);
        fs::write(&path, text).map_err(|e| format!("{}: {e}", path.display()))
    };
    let (not_before, not_after) = always();
    let ca = Cert::authority("adtb test authority");
    write("ca.pem", pem("CERTIFICATE", &ca.der))?;
    for (name, server) in [("server", Some("127.0.0.1")), ("client", None)] {
        let cert = ca.issue(&Profile {
            subject: &[("CN", name)],
            server,
            not_before,
            not_after,
        });
        write(&format!("{name}.pem"), pem("CERTIFICATE", &cert.der))?;
        write(&format!("{name}.key"), pem("PRIVATE KEY", &cert.key))?;
    }
    Ok(())
}
