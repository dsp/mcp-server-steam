// A scripted browser, as far as a sign-in needs one: it keeps cookies,
// follows redirects and the refresh of a page, and submits a form. It runs
// no scripts, and neither do the pages of the server.
//
// One simplification: cookies are kept per origin (scheme, host and port).
// A real browser shares them between ports of one host, but here the
// server and the stand-in for Steam are two ports of 127.0.0.1 where in
// production they are two different sites, and per origin is what keeps
// their cookies apart as they would be.

const MAX_HOPS = 12;

const unescapeHtml = (text) => text
  .replaceAll('&lt;', '<')
  .replaceAll('&gt;', '>')
  .replaceAll('&quot;', '"')
  .replaceAll('&#x27;', "'")
  .replaceAll('&#39;', "'")
  .replaceAll('&amp;', '&');

const attribute = (tag, name) => {
  const match = new RegExp(`\\s${name}="([^"]*)"`, 'i').exec(tag);
  return match ? unescapeHtml(match[1]) : undefined;
};

/** A page the browser arrived at. */
class Page {
  constructor(url, response, body) {
    this.url = url;
    this.status = response.status;
    this.headers = response.headers;
    this.body = body;
  }

  /** The text of the first `<h1>`. */
  get heading() {
    const match = /<h1[^>]*>([\s\S]*?)<\/h1>/i.exec(this.body);
    return match ? unescapeHtml(match[1].replace(/<[^>]+>/g, '')).trim() : undefined;
  }

  /** The page as a reader sees it: tags removed, whitespace folded. */
  get text() {
    return unescapeHtml(this.body.replace(/<style[\s\S]*?<\/style>/gi, '').replace(/<[^>]+>/g, ' ')).replace(/\s+/g, ' ').trim();
  }

  /** Where a `<meta http-equiv="refresh">` sends the browser, if the page has one. */
  get refresh() {
    const tag = /<meta[^>]+http-equiv="refresh"[^>]*>/i.exec(this.body)?.[0];
    const content = tag && attribute(tag, 'content');
    const target = content && /^\s*\d+\s*;\s*url=(.*)$/i.exec(content)?.[1];
    return target ? new URL(target, this.url).href : undefined;
  }

  /** The one form of the page: where it goes, its hidden fields, its submit buttons. */
  get form() {
    const forms = [...this.body.matchAll(/<form\b[^>]*>[\s\S]*?<\/form>/gi)].map((match) => match[0]);
    if (forms.length !== 1) throw new Error(`expected one form on ${this.url}, found ${forms.length}:\n${this.body}`);
    const open = /<form\b[^>]*>/i.exec(forms[0])[0];
    const fields = {};
    for (const [input] of forms[0].matchAll(/<input\b[^>]*>/gi)) {
      if (attribute(input, 'name') !== undefined) fields[attribute(input, 'name')] = attribute(input, 'value') ?? '';
    }
    const buttons = [...forms[0].matchAll(/<button\b[^>]*>/gi)].map(([button]) => ({
      name: attribute(button, 'name'),
      value: attribute(button, 'value'),
    }));
    return {
      method: (attribute(open, 'method') ?? 'get').toUpperCase(),
      action: new URL(attribute(open, 'action') ?? '', this.url).href,
      fields,
      buttons,
    };
  }
}

export class Browser {
  /** origin -> (name -> value) */
  #jar = new Map();
  /** Every URL requested, oldest first, as `METHOD url`. */
  history = [];

  /** Puts a cookie in the jar, as if an earlier visit had set it. */
  setCookie(origin, name, value) {
    const cookies = this.#jar.get(new URL(origin).origin) ?? new Map();
    cookies.set(name, value);
    this.#jar.set(new URL(origin).origin, cookies);
    return this;
  }

  cookies(origin) {
    return Object.fromEntries(this.#jar.get(new URL(origin).origin) ?? []);
  }

  #remember(url, response) {
    const origin = new URL(url).origin;
    const cookies = this.#jar.get(origin) ?? new Map();
    for (const line of response.headers.getSetCookie()) {
      const [pair, ...attributes] = line.split(';').map((part) => part.trim());
      const at = pair.indexOf('=');
      const [name, value] = [pair.slice(0, at), pair.slice(at + 1)];
      const expired = attributes.some((attr) => /^max-age=0$/i.test(attr));
      if (value === '' || expired) cookies.delete(name);
      else cookies.set(name, value);
    }
    this.#jar.set(origin, cookies);
  }

  async #request(method, url, { body, headers = {} } = {}) {
    const cookies = this.#jar.get(new URL(url).origin);
    this.history.push(`${method} ${url}`);
    const response = await fetch(url, {
      method,
      redirect: 'manual',
      body,
      headers: {
        accept: 'text/html,application/xhtml+xml',
        ...(cookies?.size && { cookie: [...cookies].map(([name, value]) => `${name}=${value}`).join('; ') }),
        ...headers,
      },
    });
    this.#remember(url, response);
    return response;
  }

  /** Follows redirects, and refreshes of pages, to the page where the browser comes to rest. */
  async #settle(url, response) {
    for (let hop = 0; hop < MAX_HOPS; hop += 1) {
      if ([301, 302, 303, 307, 308].includes(response.status)) {
        const location = response.headers.get('location');
        if (!location) throw new Error(`${url} redirected (${response.status}) without a Location`);
        await response.body?.cancel();
        url = new URL(location, url).href;
        response = await this.#request('GET', url);
        continue;
      }
      const page = new Page(url, response, await response.text());
      if (!page.refresh) return page;
      url = page.refresh;
      response = await this.#request('GET', url);
    }
    throw new Error(`the browser was still being sent on after ${MAX_HOPS} hops: ${this.history.join(' -> ')}`);
  }

  /** Types `url` into the address bar. */
  async open(url) {
    const href = String(url);
    return this.#settle(href, await this.#request('GET', href));
  }

  /**
   * Presses the button of the page's form whose value is `press`.
   *
   * The pages of the server send `Referrer-Policy: no-referrer`, under
   * which a browser states the origin of a form post as `null`.
   */
  async submit(page, press) {
    const { method, action, fields, buttons } = page.form;
    const button = buttons.find((candidate) => candidate.value === press);
    if (!button) throw new Error(`no "${press}" button on ${page.url}: ${JSON.stringify(buttons)}`);
    if (method !== 'POST') throw new Error(`expected a POST form on ${page.url}, it is ${method}`);
    const body = new URLSearchParams({ ...fields, [button.name]: button.value });
    const response = await this.#request('POST', action, {
      body: body.toString(),
      headers: { 'content-type': 'application/x-www-form-urlencoded', origin: 'null' },
    });
    return this.#settle(action, response);
  }
}
