// 把已构建的 dist/ 打成签名 CRX3 拖拽安装包，并产出带顶层文件夹的解压安装 zip。
// 同时把 dist-firefox/ 打成 .xpi（Firefox 企业策略静默安装用）。
// 发布用签名密钥固定为 dist.pem（git 忽略），因此扩展 ID 恒定（改密钥 = 换 ID，勿动）。
// 没有 dist.pem 时：默认生成一次性临时密钥（扩展 ID 随机，仅供 CI / 本地验证），并在日志里明示；
// 加 --require-key（或环境变量 SWOOP_REQUIRE_CRX_KEY=1）则缺密钥直接失败，发布打包必须带它。
// 用法：node scripts/package-crx.mjs [--out=目录] [--require-key]，默认输出到仓库的 target/packages/。
import { createHash } from "node:crypto";
import { createPrivateKey, createPublicKey, generateKeyPairSync, sign, verify } from "node:crypto";
import { existsSync, mkdirSync, readFileSync, writeFileSync } from "node:fs";
import { resolve } from "node:path";
import { fileURLToPath } from "node:url";
import { zipDirectory } from "./zip.mjs";

/** CRX3 的 protobuf 编码：varint 长度 + bytes 字段。 */
const varint = (n) => {
  const bytes = [];
  do {
    let b = n & 0x7f;
    n >>>= 7;
    if (n) b |= 0x80;
    bytes.push(b);
  } while (n);
  return Buffer.from(bytes);
};
const fieldBytes = (num, data) => Buffer.concat([varint((num << 3) | 2), varint(data.length), data]);
const u32le = (n) => {
  const b = Buffer.alloc(4);
  b.writeUInt32LE(n, 0);
  return b;
};

/** 用 dist.pem 把 zip 包签成 CRX3，返回 { crx, id } 并做完整自检。 */
export function buildCrx(zip, pem) {
  const key = createPrivateKey(pem);
  const pubDer = createPublicKey(key).export({ type: "spki", format: "der" });
  const crxId = createHash("sha256").update(pubDer).digest().subarray(0, 16);

  const signedData = fieldBytes(1, crxId); // SignedData { crx_id }
  // Chromium（crx3）签名输入：context + LE32(SignedData 长度) + SignedData + zip（无字段标签）
  const toSign = Buffer.concat([Buffer.from("CRX3 SignedData\0", "binary"), u32le(signedData.length), signedData, zip]);
  const signed = sign("RSA-SHA256", toSign, key);
  // Chromium components/crx_file/crx3.proto：每个 RSA 证明直接作为一个字段 2 写入。
  const proof = Buffer.concat([fieldBytes(1, pubDer), fieldBytes(2, signed)]);
  const header = Buffer.concat([
    fieldBytes(2, proof), // sha256_with_rsa
    fieldBytes(10000, signedData), // signed_header_data
  ]);
  const crx = Buffer.concat([Buffer.from("Cr24"), u32le(3), u32le(header.length), header, zip]);

  // 自检签名，失败直接中止打包；成品包的独立解码与验签见 package-crx.test.mjs。
  if (!verify("RSA-SHA256", toSign, createPublicKey(key), signed)) {
    throw new Error("CRX3 自签名校验失败");
  }
  const id = [...crxId].map((b) => String.fromCharCode(97 + (b >> 4)) + String.fromCharCode(97 + (b & 0xf))).join("");
  return { crx, id };
}

/**
 * 取签名密钥：dist.pem 存在就用；否则 requireKey 时报错，非发布场景生成一次性密钥。
 * 返回 { pem, ephemeral }。
 */
export function loadSigningKey({ keyPath = "dist.pem", requireKey = false } = {}) {
  if (existsSync(keyPath)) return { pem: readFileSync(keyPath), ephemeral: false };
  if (requireKey) {
    throw new Error(`缺少 CRX 签名密钥 ${resolve(keyPath)}：发布打包必须使用固定密钥，否则扩展 ID 会变`);
  }
  const { privateKey } = generateKeyPairSync("rsa", { modulusLength: 2048 });
  return { pem: privateKey.export({ type: "pkcs8", format: "pem" }), ephemeral: true };
}

/** 解析命令行参数。 */
export function parseArgs(argv, env = process.env) {
  return {
    out: resolve(argv.find((arg) => arg.startsWith("--out="))?.slice(6) ?? "../target/packages"),
    requireKey: argv.includes("--require-key") || env.SWOOP_REQUIRE_CRX_KEY === "1",
  };
}

/** 打包 dist/（CRX3 + 解压安装 zip）与 dist-firefox/（xpi）到 out，返回写出的文件路径。 */
export function packageExtension({ out, requireKey = false, log = console.log }) {
  const version = JSON.parse(readFileSync("package.json", "utf8")).version;
  if (!existsSync("dist/manifest.json")) throw new Error("dist/ 未构建，先运行 npm run build");
  const manifestVersion = JSON.parse(readFileSync("dist/manifest.json", "utf8")).version;
  if (manifestVersion !== version) {
    throw new Error(`dist/manifest.json 版本 ${manifestVersion} 与 package.json 版本 ${version} 不一致，先运行 npm run build`);
  }

  const { pem, ephemeral } = loadSigningKey({ requireKey });
  const zip = zipDirectory("dist");
  const { crx, id } = buildCrx(zip, pem);
  if (ephemeral) {
    log(`警告：未找到 dist.pem，使用一次性临时密钥签名，扩展 ID ${id} 仅本次有效，不可用于发布`);
  }

  mkdirSync(out, { recursive: true });
  const written = [];
  // 随包信息文件：browser-bridge 与安装包据此拿到扩展 ID 和版本（稳定文件名，不含版本号）
  const infoPath = resolve(out, "swoop-extension-info.json");
  writeFileSync(infoPath, JSON.stringify({ chromium_id: id, version }, null, 2) + "\n");
  written.push(infoPath);

  const name = `swoop-extension-chromium-${version}.crx`;
  writeFileSync(resolve(out, name), crx);
  writeFileSync(resolve(out, `${name}.sha256`), `${createHash("sha256").update(crx).digest("hex")}  ${name}\n`);
  written.push(resolve(out, name));
  log(`${resolve(out, name)} (${crx.length} bytes, id ${id})`);

  const unpacked = zipDirectory("dist", "swoop-extension");
  const unpackedName = `swoop-extension-chromium-${version}-unpacked.zip`;
  writeFileSync(resolve(out, unpackedName), unpacked);
  written.push(resolve(out, unpackedName));
  log(`${resolve(out, unpackedName)} (${unpacked.length} bytes)`);

  if (existsSync("dist-firefox/manifest.json")) {
    const xpi = zipDirectory("dist-firefox");
    const xpiName = `swoop-extension-firefox-${version}.xpi`;
    writeFileSync(resolve(out, xpiName), xpi);
    writeFileSync(resolve(out, `${xpiName}.sha256`), `${createHash("sha256").update(xpi).digest("hex")}  ${xpiName}\n`);
    written.push(resolve(out, xpiName));
    log(`${resolve(out, xpiName)} (${xpi.length} bytes)`);
  }
  return written;
}

if (process.argv[1] && resolve(process.argv[1]) === fileURLToPath(import.meta.url)) {
  packageExtension(parseArgs(process.argv.slice(2)));
}
