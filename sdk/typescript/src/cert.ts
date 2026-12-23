import { createHash } from "node:crypto";

const SEQUENCE = 0x30;
const OID = 0x06;

/** Returns the contents of the DER element of `tag` at `at` and where it ends. */
function element(
  der: Uint8Array,
  at: number,
  tag: number,
): { body: Uint8Array; end: number } | undefined {
  const first = der[at + 1];
  if (der[at] !== tag || first === undefined) return undefined;
  let length = first;
  let start = at + 2;
  if (first >= 0x80) {
    const n = first & 0x7f;
    const bytes = der.subarray(start, start + n);
    if (n === 0 || n > 4 || bytes.length < n) return undefined;
    length = bytes.reduce((acc, b) => acc * 256 + b, 0);
    start += n;
  }
  const end = start + length;
  return end > der.length ? undefined : { body: der.subarray(start, end), end };
}

/** The hash `tls-server-end-point` names for each signature algorithm, by its identifier's hex. */
const HASHES = new Map<string, "sha256" | "sha384" | "sha512">([
  ["2a864886f70d010104", "sha256"],
  ["2a864886f70d010105", "sha256"],
  ["2a864886f70d01010b", "sha256"],
  ["2a864886f70d01010c", "sha384"],
  ["2a864886f70d01010d", "sha512"],
  ["2a8648ce3d0401", "sha256"],
  ["2a8648ce3d040302", "sha256"],
  ["2a8648ce3d040303", "sha384"],
  ["2a8648ce3d040304", "sha512"],
  ["2b6570", "sha256"],
]);

/**
 * Returns the `tls-server-end-point` channel binding data of the DER certificate `der`, or
 * undefined for a signature algorithm whose hash it does not know.
 */
export function endPoint(der: Uint8Array): Uint8Array | undefined {
  const whole = element(der, 0, SEQUENCE);
  const signed = whole?.end === der.length ? element(whole.body, 0, SEQUENCE) : undefined;
  const algorithm = whole && signed && element(whole.body, signed.end, SEQUENCE);
  const oid = algorithm && element(algorithm.body, 0, OID);
  const hash = oid && HASHES.get(Buffer.from(oid.body).toString("hex"));
  return hash && createHash(hash).update(der).digest();
}
