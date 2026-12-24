// Copyright (C) 2026, François-Guillaume Fernandez.

// This program is licensed under the Apache License 2.0.
// See LICENSE or go to <https://www.apache.org/licenses/LICENSE-2.0> for full license details.

// Serves the docs, or their Markdown version when the client asks for it.
export default {
  async fetch(request, env) {
    const url = new URL(request.url);
    let response = await env.ASSETS.fetch(request);
    if (!url.pathname.endsWith("/")) return response;

    if (request.headers.get("Accept")?.includes("text/markdown")) {
      const markdown = await env.ASSETS.fetch(new URL("index.md", url));
      if (markdown.ok) {
        response = new Response(markdown.body, { headers: { "Content-Type": "text/markdown; charset=utf-8" } });
      }
    }
    response = new Response(response.body, response);
    response.headers.append("Vary", "Accept");
    response.headers.set("Link", '</lint-my-headers/llms.txt>; rel="describedby"; type="text/plain"');
    return response;
  },
};
