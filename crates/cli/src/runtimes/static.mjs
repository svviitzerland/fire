// Serves a website. Gets directories, and uses the first one with an index.html in it or below it.
// With --app, paths without a file get the index.html, for apps that handle them in the browser.
import fs from "node:fs";
import http from "node:http";
import path from "node:path";

const args = process.argv.slice(2);
const app = args[0] === "--app" && args.shift();
const find = (dir, depth) => {
  if (fs.existsSync(path.join(dir, "index.html"))) return dir;
  if (depth === 0 || !fs.existsSync(dir)) return;
  for (const entry of fs.readdirSync(dir, { withFileTypes: true })) {
    const found = entry.isDirectory() && find(path.join(dir, entry.name), depth - 1);
    if (found) return found;
  }
};
const root = args.map((dir) => find(path.resolve(dir), 2)).find(Boolean);
if (!root) throw new Error(`there is no index.html in ${args.join(", ")}`);

const TYPES = {
  html: "text/html", css: "text/css", js: "text/javascript", mjs: "text/javascript", json: "application/json",
  map: "application/json", txt: "text/plain", md: "text/plain", xml: "application/xml", csv: "text/csv",
  svg: "image/svg+xml", png: "image/png", jpg: "image/jpeg", jpeg: "image/jpeg", gif: "image/gif", webp: "image/webp",
  avif: "image/avif", ico: "image/x-icon", woff: "font/woff", woff2: "font/woff2", ttf: "font/ttf", otf: "font/otf",
  wasm: "application/wasm", pdf: "application/pdf", mp4: "video/mp4", webm: "video/webm", mp3: "audio/mpeg",
  webmanifest: "application/manifest+json",
};
const isFile = (file) => fs.statSync(file, { throwIfNoEntry: false })?.isFile();

http
  .createServer((request, response) => {
    const plain = (status, text, headers) =>
      response.writeHead(status, { "Content-Type": "text/plain", ...headers }).end(request.method === "HEAD" ? "" : text);
    if (!["GET", "HEAD"].includes(request.method)) return plain(405, "this is a website\n", { Allow: "GET, HEAD" });
    let wanted;
    try {
      wanted = decodeURIComponent(request.url.split("?")[0]);
    } catch {
      return plain(400, "bad address\n");
    }
    // Resolved from the root first, so that ".." can't leave it.
    const clean = path.posix.normalize("/" + wanted);
    if (clean.includes("\0") || clean.split("/").some((part) => part.startsWith(".") && part !== ".well-known")) {
      return plain(404, "not found\n");
    }
    const file = path.join(root, clean);
    let [status, found] = [200, [file, file + ".html", path.join(file, "index.html")].find(isFile)];
    if (found && found.endsWith("/index.html") && !clean.endsWith("/") && !isFile(file)) {
      return plain(301, "", { Location: clean.replace(/^\/+/, "/") + "/" });
    }
    if (!found && app && !path.extname(clean)) found = path.join(root, "index.html");
    if (!found) [status, found] = [404, [path.join(root, "404.html")].find(isFile)];
    if (!found) return plain(404, "not found\n");

    const { size, mtime } = fs.statSync(found);
    const tag = `"${size.toString(36)}-${mtime.getTime().toString(36)}"`;
    if (status === 200 && request.headers["if-none-match"] === tag) return response.writeHead(304, { ETag: tag }).end();
    const type = TYPES[path.extname(found).slice(1).toLowerCase()] ?? "application/octet-stream";
    const headers = { "Content-Type": /^text|json|xml|javascript/.test(type) ? `${type}; charset=utf-8` : type, ETag: tag };
    headers["Accept-Ranges"] = "bytes";
    // Video players ask for parts.
    const range = status === 200 && /^bytes=(\d*)-(\d*)$/.exec(request.headers.range ?? "");
    let [start, end] = [0, size - 1];
    if (range && (range[1] || range[2])) {
      if (range[1]) [start, end] = [Number(range[1]), range[2] ? Math.min(Number(range[2]), end) : end];
      else start = Math.max(0, size - Number(range[2]));
      if (start > end) return plain(416, "", { "Content-Range": `bytes */${size}` });
      [status, headers["Content-Range"]] = [206, `bytes ${start}-${end}/${size}`];
    }
    headers["Content-Length"] = size ? end - start + 1 : 0;
    response.writeHead(status, headers);
    if (request.method === "HEAD" || size === 0) return response.end();
    fs.createReadStream(found, { start, end }).on("error", () => response.destroy()).pipe(response);
  })
  .listen(Number(process.env.PORT));
