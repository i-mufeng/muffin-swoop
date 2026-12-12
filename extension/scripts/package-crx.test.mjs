// package-crx.mjs 的端到端自检：用临时 RSA 密钥打一个 CRX3，
// 再按 Chromium 的解析路径完整走一遍（protobuf 解析 → 重建签名输入 → 验签）。
import { generateKeyPairSync, createHash, createPublicKey, verify } from "node:crypto";
import { describe, expect, it } from "vitest";
import { buildCrx, loadSigningKey, parseArgs } from "./package-crx.mjs";
import { zipDirectory } from "./zip.mjs";
import { mkdtempSync, mkdirSync, writeFileSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

function readVarint(buf, i) {
  let n = 0;
  let shift = 0;
  while (i < buf.length && shift < 32) {
    const b = buf[i++];
    n |= (b & 0x7f) << shift;
    shift += 7;
    if (!(b & 0x80)) return [n, i];
  }
  throw new Error("CRX3 varint 损坏");
}

/** 独立读取本打包器单签名 CRX3 的各层 protobuf，按字段号取值，不依赖写入顺序。 */
function readFields(buf) {
  const fields = new Map();
  for (let i = 0; i < buf.length;) {
    const [key, j] = readVarint(buf, i);
    const [len, k] = readVarint(buf, j);
    const num = key >>> 3;
    if ((key & 7) !== 2 || !num || fields.has(num) || len < 0 || k + len > buf.length) {
      throw new Error("CRX3 字段损坏");
    }
    fields.set(num, buf.subarray(k, k + len));
    i = k + len;
  }
  return fields;
}

describe("buildCrx", () => {
  it("产出可通过 Chromium 验签路径的 CRX3", () => {
    const dir = mkdtempSync(join(tmpdir(), "swoop-crx-test-"));
    mkdirSync(join(dir, "dist"));
    writeFileSync(join(dir, "dist", "manifest.json"), JSON.stringify({ manifest_version: 3, version: "0.0.1" }));
    const zip = zipDirectory(join(dir, "dist"));
    const { privateKey, publicKey } = generateKeyPairSync("rsa", { modulusLength: 2048 });
    const pem = privateKey.export({ type: "pkcs8", format: "pem" });
    const { crx, id } = buildCrx(zip, pem);
    rmSync(dir, { recursive: true, force: true });

    expect(crx.subarray(0, 4).toString("binary")).toBe("Cr24");
    expect(crx.readUInt32LE(4)).toBe(3);
    const headerLen = crx.readUInt32LE(8);
    const header = crx.subarray(12, 12 + headerLen);
    const archive = crx.subarray(12 + headerLen);
    expect(archive).toEqual(zip);

    // 字段号来自 https://chromium.googlesource.com/chromium/src/+/main/components/crx_file/crx3.proto
    const fields = readFields(header);
    expect([...fields.keys()].sort((a, b) => a - b)).toEqual([2, 10000]);
    const proof = readFields(fields.get(2)); // sha256_with_rsa 直接包含 AsymmetricKeyProof
    const pubRaw = proof.get(1);
    const sig = proof.get(2);
    expect(pubRaw).toEqual(publicKey.export({ type: "spki", format: "der" }));

    // 同一公钥始终生成同一个扩展 ID：公钥 SHA-256 的前 16 字节，十六进制数字映射为 a–p。
    const signedData = fields.get(10000);
    const crxId = readFields(signedData).get(1);
    const digest = createHash("sha256").update(pubRaw).digest().subarray(0, 16);
    expect(crxId).toEqual(digest);
    const expectedId = digest.toString("hex").replace(/./g, (digit) => "abcdefghijklmnop"[parseInt(digit, 16)]);
    expect(id).toBe(expectedId);
    expect(buildCrx(Buffer.from("another archive"), pem).id).toBe(expectedId);

    // 只用成品包里的数据重建签名输入并验签（与 Chromium 的 crx_verifier.cc 一致）。
    const key = createPublicKey({ key: pubRaw, format: "der", type: "spki" });
    const toSign = Buffer.concat([
      Buffer.from("CRX3 SignedData\0", "binary"),
      (() => {
        const b = Buffer.alloc(4);
        b.writeUInt32LE(signedData.length, 0);
        return b;
      })(),
      signedData,
      archive,
    ]);
    expect(verify("RSA-SHA256", toSign, key, sig)).toBe(true);
    toSign[toSign.length - 1] ^= 1;
    expect(verify("RSA-SHA256", toSign, key, sig)).toBe(false);
  });
});

describe("loadSigningKey", () => {
  it("没有密钥文件时生成可用的一次性密钥，并标记为临时", () => {
    const missing = join(tmpdir(), "swoop-crx-no-such-key.pem");
    const { pem, ephemeral } = loadSigningKey({ keyPath: missing });
    expect(ephemeral).toBe(true);
    expect(buildCrx(Buffer.from("zip"), pem).id).toHaveLength(32);
  });

  it("要求固定密钥时缺文件直接报错", () => {
    const missing = join(tmpdir(), "swoop-crx-no-such-key.pem");
    expect(() => loadSigningKey({ keyPath: missing, requireKey: true })).toThrow(/缺少 CRX 签名密钥/);
  });

  it("存在密钥文件时原样读取", () => {
    const dir = mkdtempSync(join(tmpdir(), "swoop-crx-key-"));
    const { privateKey } = generateKeyPairSync("rsa", { modulusLength: 2048 });
    const keyPath = join(dir, "dist.pem");
    writeFileSync(keyPath, privateKey.export({ type: "pkcs8", format: "pem" }));
    const { ephemeral } = loadSigningKey({ keyPath, requireKey: true });
    rmSync(dir, { recursive: true, force: true });
    expect(ephemeral).toBe(false);
  });
});

describe("parseArgs", () => {
  it("解析 --out 与 --require-key，环境变量也能要求密钥", () => {
    expect(parseArgs(["--out=x", "--require-key"], {})).toMatchObject({ requireKey: true });
    expect(parseArgs([], { SWOOP_REQUIRE_CRX_KEY: "1" }).requireKey).toBe(true);
    expect(parseArgs([], {}).requireKey).toBe(false);
  });
});
