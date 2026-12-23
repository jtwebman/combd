// combd.dev: src/ and posts/*.md into app/static/, with a feed, a sitemap,
// and a .gz and .br beside each text file (combd serves those as they are).
// A post with `draft: true` is left out. npm ci && node build.mjs
import { readFileSync as read, writeFileSync, mkdirSync, rmSync, readdirSync, copyFileSync, existsSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { gzipSync, brotliCompressSync } from "node:zlib";
import { marked } from "marked";
process.chdir(dirname(fileURLToPath(import.meta.url)));
const OUT = "app/static", URL_ = "https://combd.dev";
const esc = (s) => s.replace(/&/g, "&amp;").replace(/</g, "&lt;").replace(/>/g, "&gt;").replace(/"/g, "&quot;");
rmSync(OUT, { recursive: true, force: true });
const put = (path, text) => {
  const f = join(OUT, path);
  mkdirSync(dirname(f), { recursive: true });
  writeFileSync(f, text);
  writeFileSync(f + ".gz", gzipSync(text, { level: 9 }));
  writeFileSync(f + ".br", brotliCompressSync(text));
};
const day = (d) => new Date(d + "T00:00:00Z").toLocaleDateString("en-US", { dateStyle: "long", timeZone: "UTC" });
const page = ({ path, title, description, body, type = "website", ld }) => `<!doctype html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>${esc(title)}</title>
<meta name="description" content="${esc(description)}">
${path === null ? '<meta name="robots" content="noindex">' : `<link rel="canonical" href="${URL_}${path}">
<meta property="og:url" content="${URL_}${path}">`}
<meta property="og:type" content="${type}">
<meta property="og:site_name" content="combd">
<meta property="og:title" content="${esc(title)}">
<meta property="og:description" content="${esc(description)}">
<meta property="og:image" content="${URL_}/og.png">
<meta name="twitter:card" content="summary_large_image">
<link rel="icon" href="/favicon.svg" type="image/svg+xml">
<link rel="alternate" type="application/atom+xml" title="combd blog" href="/feed.xml">
<link rel="preload" href="/archivo.woff2" as="font" type="font/woff2" crossorigin>
<link rel="stylesheet" href="/style.css">
${ld ? `<script type="application/ld+json">${JSON.stringify(ld).replace(/</g, "\\u003c")}</script>` : ""}
</head>
<body>
<header class="honey"><nav aria-label="Main"><a class="logo" href="/">${read("src/favicon.svg", "utf8").trim().replace("<svg", '<svg aria-hidden="true"')}combd</a><a href="https://docs.combd.dev">Docs</a><a href="/blog/">Blog</a><a href="https://github.com/jtwebman/combd">GitHub</a></nav></header>
<main>
${body}
</main>
<footer><span>combd is open source under Apache-2.0.</span><a href="https://docs.combd.dev/quickstart.html">Quickstart</a><a href="https://docs.combd.dev/security.html">Security</a><a href="/feed.xml">Feed</a><a href="https://github.com/jtwebman/combd">GitHub</a></footer>
</body>
</html>
`;
const posts = readdirSync("posts").filter((f) => f.endsWith(".md")).map((f) => {
  const m = read(`posts/${f}`, "utf8").match(/^---\n([\s\S]*?)\n---\n([\s\S]*)$/);
  if (!m) throw new Error(`posts/${f}: no front matter`);
  const p = Object.fromEntries(m[1].split("\n").map((l) => [l.slice(0, l.indexOf(":")), l.slice(l.indexOf(":") + 1).trim()]));
  for (const k of ["title", "description", "date"]) if (!p[k]) throw new Error(`posts/${f}: no ${k}`);
  return { ...p, path: `/blog/${f.slice(0, -3)}/`, md: m[2] };
}).filter((p) => p.draft !== "true").sort((a, b) => b.date.localeCompare(a.date) || a.path.localeCompare(b.path));
const list = `<ul class="list">${posts.map((p) => `<li><a href="${p.path}">${esc(p.title)}</a><p>${esc(p.description)}</p></li>`).join("")}</ul>`;
const home = "Self-hosted Durable Objects in Rust: a tiny server with its own SQLite database for every room, game, or document. One binary, on one machine or a fleet over your S3 or R2 bucket.";
put("index.html", page({ path: "/", title: "combd: self-hosted Durable Objects", description: home, body: read("src/index.html", "utf8").replace("<!--posts-->", () => list),
  ld: { "@context": "https://schema.org", "@type": "SoftwareSourceCode", name: "combd", description: home, url: URL_, codeRepository: "https://github.com/jtwebman/combd", programmingLanguage: "Rust", license: "https://www.apache.org/licenses/LICENSE-2.0" } }));
put("blog/index.html", page({ path: "/blog/", title: "combd blog", description: "Notes on self-hosting Durable Objects, SQLite, S3, WebAssembly, and what breaks along the way.", body: `<section class="band"><article><h1>Blog</h1><p class="lead">Notes on self-hosting Durable Objects, and what breaks along the way.</p>${list}</article></section>` }));
for (const p of posts) put(p.path.slice(1) + "index.html", page({ ...p, title: p.title, type: "article",
  body: `<section class="band"><article><h1>${esc(p.title)}</h1><p class="cap"><time datetime="${p.date}">${day(p.date)}</time></p>${marked.parse(p.md).replace(/<table>/g, '<div class="t"><table>').replace(/<\/table>/g, "</table></div>")}</article></section>`,
  ld: { "@context": "https://schema.org", "@type": "BlogPosting", headline: p.title, description: p.description, datePublished: p.date, url: URL_ + p.path, image: URL_ + "/og.png", publisher: { "@type": "Organization", name: "combd", url: URL_ } } }));
put("404.html", page({ path: null, title: "Page not found", description: "This page isn't here.", body: '<section class="band"><article><h1>That page isn\'t here</h1><p>Try <a href="/">the home page</a> or <a href="https://docs.combd.dev">the docs</a>.</p></article></section>' }));
put("sitemap.xml", `<?xml version="1.0" encoding="UTF-8"?>\n<urlset xmlns="http://www.sitemaps.org/schemas/sitemap/0.9">${["/", "/blog/", ...posts.map((p) => p.path)].map((u) => `<url><loc>${URL_}${u}</loc></url>`).join("")}</urlset>\n`);
put("robots.txt", `User-agent: *\nAllow: /\nSitemap: ${URL_}/sitemap.xml\n`);
put("feed.xml", `<?xml version="1.0" encoding="utf-8"?>\n<feed xmlns="http://www.w3.org/2005/Atom"><title>combd blog</title><id>${URL_}/blog/</id><link href="${URL_}/blog/"/><link rel="self" href="${URL_}/feed.xml"/><author><name>combd</name></author><updated>${posts[0].date}T00:00:00Z</updated>${posts.map((p) => `<entry><title>${esc(p.title)}</title><id>${URL_}${p.path}</id><link href="${URL_}${p.path}"/><updated>${p.date}T00:00:00Z</updated><summary>${esc(p.description)}</summary></entry>`).join("")}</feed>\n`);
for (const f of ["style.css", "favicon.svg"]) put(f, read(`src/${f}`, "utf8"));
for (const f of ["archivo.woff2", "og.png"]) if (existsSync(`src/${f}`)) copyFileSync(`src/${f}`, join(OUT, f)); else throw new Error(`src/${f} is missing`);
console.log(`site: ${OUT} (${posts.length} posts)`);
