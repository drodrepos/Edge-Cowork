import { inflateRawSync } from "node:zlib";

/**
 * Every part's text except the one holding the time it was built, read
 * from the archive's own directory. For tests, which run under Node.
 */
export function parts(bytes: Uint8Array): Record<string, string> {
  const buf = Buffer.from(bytes);
  const end = buf.lastIndexOf(Buffer.from([0x50, 0x4b, 0x05, 0x06]));
  const count = buf.readUInt16LE(end + 10);
  let at = buf.readUInt32LE(end + 16);
  const out: Record<string, string> = {};
  for (let i = 0; i < count; i++) {
    const method = buf.readUInt16LE(at + 10);
    const size = buf.readUInt32LE(at + 20);
    const nameLen = buf.readUInt16LE(at + 28);
    const extraLen = buf.readUInt16LE(at + 30);
    const commentLen = buf.readUInt16LE(at + 32);
    const local = buf.readUInt32LE(at + 42);
    const name = buf.toString("utf8", at + 46, at + 46 + nameLen);
    const dataAt =
      local + 30 + buf.readUInt16LE(local + 26) + buf.readUInt16LE(local + 28);
    const data = buf.subarray(dataAt, dataAt + size);
    const text = (method === 8 ? inflateRawSync(data) : data).toString("utf8");
    if (name !== "docProps/core.xml") out[name] = text;
    at += 46 + nameLen + extraLen + commentLen;
  }
  return out;
}
