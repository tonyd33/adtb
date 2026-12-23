import assert from "node:assert/strict";
import { createHash } from "node:crypto";
import { test } from "node:test";

import { endPoint } from "../../src/cert.ts";
import { ConnectError } from "../../src/errors.ts";
import { Scram, prove } from "../../src/scram.ts";
import { hex, shown } from "../hex.ts";

const utf8 = (text: string): Uint8Array => new TextEncoder().encode(text);

test("the proof and the server signature are those of the RFC 7677 exchange", async () => {
  const nonce = "rOprNGfwEbeRWgbNEkqO%hvYDpWUa2RaTCAfuxFIlj)hNlF$k0";
  const auth =
    `n=user,r=rOprNGfwEbeRWgbNEkqO,r=${nonce},s=W22ZaJ0SNY7soEsUEjb6gQ==,i=4096,` +
    `c=biws,r=${nonce}`;
  const salt = Buffer.from("W22ZaJ0SNY7soEsUEjb6gQ==", "base64");
  const { proof, signature } = await prove("pencil", salt, 4096, auth);
  assert.equal(Buffer.from(proof).toString("base64"), "dHzbZapWIk4jUhN+Ute9ytag9zjfMHgsqmmiz7AndVQ=");
  assert.equal(Buffer.from(signature).toString("base64"), "6rriTRBi23WpRR/wtup+mMhUZUn/dB5nLTJRsjl95G4=");
});

test("a password proves alike in every form NFKC maps to one", async () => {
  const [a, b] = await Promise.all(
    ["ﬁle", "file"].map((p) => prove(p, hex("00"), 4096, "auth")),
  );
  assert.deepEqual(a, b);
});

test("a challenge is answered only when it is well formed and asks for 4096 to 1000000 rounds", async () => {
  const nonce = Buffer.from(new Uint8Array(18)).toString("base64");
  const answer = (challenge: string): Promise<Uint8Array> =>
    new Scram("pencil", undefined, new Uint8Array(18)).last(utf8(challenge));
  const answered = Buffer.from(await answer(`r=${nonce}more,s=AAAA,i=4096`)).toString();
  assert.ok(answered.startsWith(`c=biws,r=${nonce}more,p=`), answered);
  for (const challenge of [
    `r=${nonce}more,s=AAAA,i=4095`,
    `r=${nonce}more,s=AAAA,i=1000001`,
    `r=${nonce}more,s=AAAA,i=04096`,
    `r=${nonce}more,s=AAA,i=4096`,
    `r=${nonce},s=AAAA,i=4096`,
    `r=other,s=AAAA,i=4096`,
    `m=x,r=${nonce}more,s=AAAA,i=4096`,
    "",
  ]) {
    await assert.rejects(answer(challenge), ConnectError, challenge);
  }
});

test("a server is believed only once it signs the exchange, and challenges once", async () => {
  const scram = new Scram("pencil", hex("01 02"), new Uint8Array(18));
  const nonce = Buffer.from(new Uint8Array(18)).toString("base64");
  assert.equal(Buffer.from(scram.first()).toString(), `p=tls-server-end-point,,n=,r=${nonce}`);
  assert.throws(() => scram.verify(utf8("v=AAAA")), ConnectError, "before any challenge");
  const challenge = utf8(`r=${nonce}x,s=AAAA,i=4096`);
  const last = Buffer.from(await scram.last(challenge)).toString();
  const bound = Buffer.concat([utf8("p=tls-server-end-point,,"), hex("01 02")]).toString("base64");
  assert.ok(last.startsWith(`c=${bound},r=${nonce}x,p=`), last);
  const auth = `n=,r=${nonce},r=${nonce}x,s=AAAA,i=4096,c=${bound},r=${nonce}x`;
  const { signature } = await prove("pencil", hex("00 00 00"), 4096, auth);
  const signed = Buffer.from(signature).toString("base64");
  scram.verify(utf8(`v=${signed}`));
  for (const other of [`v=${"A".repeat(43)}=`, "v=", "e=other-error", `v=${signed},x=1`, ""]) {
    assert.throws(() => scram.verify(utf8(other)), ConnectError, other);
  }
  await assert.rejects(scram.last(challenge), ConnectError, "a second challenge");
});

test("the end point data is the certificate's hash under the hash its signature names", () => {
  const cert = (oid: string): Uint8Array => {
    const id = hex(oid);
    const algorithm = Buffer.concat([new Uint8Array([0x30, id.length + 2, 0x06, id.length]), id]);
    const body = Buffer.concat([hex("30 03 02 01 05"), algorithm, hex("03 02 00 00")]);
    return Buffer.concat([new Uint8Array([0x30, 0x81, body.length]), body]);
  };
  const cases = [
    ["md5WithRSA", "2a 86 48 86 f7 0d 01 01 04", "sha256"],
    ["sha1WithRSA", "2a 86 48 86 f7 0d 01 01 05", "sha256"],
    ["sha256WithRSA", "2a 86 48 86 f7 0d 01 01 0b", "sha256"],
    ["sha384WithRSA", "2a 86 48 86 f7 0d 01 01 0c", "sha384"],
    ["sha512WithRSA", "2a 86 48 86 f7 0d 01 01 0d", "sha512"],
    ["ecdsa-with-SHA1", "2a 86 48 ce 3d 04 01", "sha256"],
    ["ecdsa-with-SHA256", "2a 86 48 ce 3d 04 03 02", "sha256"],
    ["ecdsa-with-SHA384", "2a 86 48 ce 3d 04 03 03", "sha384"],
    ["ecdsa-with-SHA512", "2a 86 48 ce 3d 04 03 04", "sha512"],
    ["Ed25519", "2b 65 70", "sha256"],
  ] as const;
  for (const [name, oid, hash] of cases) {
    const der = cert(oid);
    const got = endPoint(der);
    assert.ok(got, name);
    assert.equal(shown(got), shown(createHash(hash).update(der).digest()), name);
    assert.equal(endPoint(der.subarray(0, der.length - 1)), undefined, `${name} cut short`);
  }
  assert.equal(endPoint(cert("2b 65 71")), undefined, "Ed448");
  assert.equal(endPoint(cert("2a 86 48 86 f7 0d 01 01 0a")), undefined, "RSASSA-PSS");
});
