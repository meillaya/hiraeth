// Hiraeth public runtime: site chrome, the global search window, and the
// browser-local shelf. No Phoenix/LiveView, no bundler, and no remote code.
import { initChrome } from "./chrome.js";
import { initSearch } from "./search.js";
import { initShelf } from "./shelf.js";
import { initRelated } from "./related.js";

initChrome();
initSearch();
initShelf();
initRelated();
