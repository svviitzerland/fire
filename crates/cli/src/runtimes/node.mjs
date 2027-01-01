// Serves handler(event) from a file over HTTP. The result can be text, bytes, anything that fits in
// JSON, or what AWS Lambda uses: {statusCode: 200, headers: {...}, body: "..."}.
import http from "node:http";
import { pathToFileURL } from "node:url";

const module = await import(pathToFileURL(process.argv[2]));
const handler = module.handler ?? module.default?.handler ?? module.default;
if (typeof handler !== "function") throw new Error("the file exports no handler function");

function answer(result) {
  let [status, headers, body] = [200, {}, result];
  if (result && typeof result === "object" && "statusCode" in result) {
    status = result.statusCode;
    headers = { ...result.headers };
    body = result.isBase64Encoded ? Buffer.from(result.body ?? "", "base64") : result.body;
  }
  let type = "text/plain; charset=utf-8";
  if (body === undefined || body === null) body = "";
  else if (body instanceof Uint8Array) type = "application/octet-stream";
  else if (typeof body !== "string") [body, type] = [JSON.stringify(body), "application/json"];
  if (!Object.keys(headers).some((key) => key.toLowerCase() === "content-type")) headers["Content-Type"] = type;
  return [status, headers, body];
}

http
  .createServer(async (request, response) => {
    let [status, headers, body] = [500, { "Content-Type": "text/plain" }, "the function failed\n"];
    try {
      const chunks = [];
      for await (const chunk of request) chunks.push(chunk);
      const url = new URL(request.url, "http://localhost");
      const event = {
        method: request.method,
        path: url.pathname,
        query: Object.fromEntries(url.searchParams),
        headers: request.headers,
        body: Buffer.concat(chunks).toString(),
      };
      // Sent while deploying, to see which memory an answer takes.
      const rehearsal = "x-fire-rehearsal" in request.headers;
      [status, headers, body] = answer(rehearsal ? "" : await handler(event));
    } catch (error) {
      console.error(error);
    }
    response.writeHead(status, headers).end(body);
  })
  .listen(Number(process.env.PORT));
