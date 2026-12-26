/**
 * macOS corrects what is typed into a web view: "tea" becomes "Tea", quotes turn curly. In a database tool that changes a search, a name or a
 * value without a word, so single-line boxes are switched to plain typing when they get the focus. Text areas choose for themselves.
 */
export function keepInputsPlain(doc: Document = document) {
  doc.addEventListener("focusin", (e) => {
    const el = e.target;
    if (!(el instanceof HTMLInputElement)) return;
    for (const [name, value] of [["autocorrect", "off"], ["autocapitalize", "off"], ["spellcheck", "false"]]) if (!el.hasAttribute(name)) el.setAttribute(name, value);
  });
}
