// Test host for the views, built on the reference AppBridge from @modelcontextprotocol/ext-apps.
// It does what a real host does with a ui:// resource: puts the HTML in a sandboxed iframe (opaque
// origin) under a CSP derived from the resource's _meta.ui.csp, and speaks the Apps protocol over
// postMessage. It is not a production host: there is no sandbox-proxy double iframe.
//
// The Node side of a test decides how the host answers. Every request from the view is handed to
// window.__hostCall(kind, params), exposed by the harness, which returns { result } or { error }.
import { AppBridge, PostMessageTransport } from '@modelcontextprotocol/ext-apps/app-bridge';

window.__wire = []; // every JSON-RPC message, both directions: [direction, message]

window.startHost = async ({ viewUrl, csp, capabilities, hostContext }) => {
  let html = await (await fetch(viewUrl)).text();
  html = html.replace('<head>', `<head><meta http-equiv="Content-Security-Policy" content="${csp}">`);

  const iframe = document.createElement('iframe');
  iframe.setAttribute('sandbox', 'allow-scripts');
  iframe.setAttribute('title', 'view');
  iframe.style.cssText = 'display:block;width:100%;height:80px;border:0';
  iframe.srcdoc = html;
  document.body.append(iframe);

  const bridge = new AppBridge(null, { name: 'test-host', version: '1.0.0' }, capabilities, { hostContext });
  const ask = async (kind, params) => {
    const answer = await window.__hostCall(kind, params);
    if (answer.error) throw new Error(answer.error);
    return answer.result;
  };
  bridge.oncalltool = (params) => ask('tools/call', params);
  bridge.onmessage = (params) => ask('ui/message', params);
  bridge.onopenlink = (params) => ask('ui/open-link', params);
  bridge.onupdatemodelcontext = (params) => ask('ui/update-model-context', params);
  bridge.onsizechange = (params) => {
    if (params.height) iframe.style.height = `${params.height}px`;
    window.__hostCall('size-changed', params);
  };
  bridge.oninitialized = () => { window.__hostCall('initialized', bridge.getAppVersion()); };

  const inner = new PostMessageTransport(iframe.contentWindow, iframe.contentWindow);
  const tap = {
    start: async () => {
      inner.onmessage = (message, extra) => { window.__wire.push(['view->host', message]); tap.onmessage?.(message, extra); };
      inner.onclose = () => tap.onclose?.();
      inner.onerror = (error) => tap.onerror?.(error);
      await inner.start();
    },
    send: async (message, options) => {
      window.__wire.push(['host->view', JSON.parse(JSON.stringify(message))]);
      return inner.send(message, options);
    },
    close: () => inner.close(),
  };
  await bridge.connect(tap);
  window.bridge = bridge;
  window.viewFrame = iframe;
};
