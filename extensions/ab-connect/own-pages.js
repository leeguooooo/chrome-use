// Which pages the relay may never drive: extension pages.
//
// chrome.debugger lets an extension attach to its own pages, and a script
// that runs in one has every permission this extension has: every tab, the
// site permission decisions, the native host. Whoever holds the relay would
// step past all of its checks (tab ownership, lent tabs, site approvals), so
// such a page is refused before it is opened, and let go of if a tab gets
// there some other way (history, a link).
//
// Any extension's page counts, not only ours: Chrome refuses the others
// anyway, and with `use_dynamic_url` our own frames carry another id.

/** Whether Chrome would show an extension page for `url`. `base` is
 *  `chrome.runtime.getURL('')`: chrome.tabs resolves a relative URL there. */
export function isExtensionPage(url, base) {
  if (typeof url !== 'string' || !url) return false;
  // What Chrome's URL parser ignores must not hide the scheme here.
  let rest = url.replace(/[\t\n\r]/g, '').replace(/^[\0-\x20]+/, '');
  for (let m; (m = /^(?:view-source|blob|filesystem):/i.exec(rest)); ) rest = rest.slice(m[0].length);
  try {
    return new URL(rest, base).protocol === 'chrome-extension:';
  } catch {
    return false;
  }
}

/** The error for a refused page. The wording is one isPermanentAttachError
 *  knows, so that nothing retries. */
export function extensionPageError(action) {
  return new Error(
    `Cannot attach to this target: ${action} refused, an extension page is not for agents to drive. ` +
      'Open it by hand if you need it.',
  );
}
