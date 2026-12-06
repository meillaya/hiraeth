/*
 * Client-side catalogue for the static build.
 *
 * The exported pages arrive pre-rendered; this script upgrades them to filter,
 * sort, paginate and search without a server. Without it the first page still
 * works, so the site degrades cleanly.
 */
(function () {
  "use strict";

  var PAGE_SIZE = 24;
  var books = null;
  var loading = null;

  function decodeCatalog(data) {
    if (!data || !Array.isArray(data.books)) return [];
    if (data.books.length === 0 || !Array.isArray(data.books[0])) return data.books;
    var authors = data.authors || [];
    var publishers = data.publishers || [];
    var series = data.series || [];
    var formats = data.formats || [];
    return data.books.map(function (row) {
      var publisher = row[3] == null ? null : publishers[row[3]];
      return {
        s: row[0],
        t: row[1],
        a: row[2] == null ? null : authors[row[2]],
        p: publisher ? publisher[0] : null,
        ps: publisher ? publisher[1] : null,
        y: row[4],
        i: row[5],
        c: (row[6] || []).map(function (index) { return series[index]; }),
        f: (row[7] || []).map(function (index) { return formats[index]; }),
        co: row[8]
      };
    });
  }

  function loadIndex() {
    if (books) return Promise.resolve(books);
    if (loading) return loading;
    loading = fetch("/catalog.json")
      .then(function (response) { return response.json(); })
      .then(function (data) {
        books = decodeCatalog(data);
        return books;
      });
    return loading;
  }

  function esc(value) {
    return String(value == null ? "" : value)
      .replace(/&/g, "&amp;")
      .replace(/</g, "&lt;")
      .replace(/>/g, "&gt;")
      .replace(/"/g, "&quot;");
  }

  function coverMarkup(book) {
    if (book.co) {
      return (
        '<img src="' + esc(book.co) + '" alt="Cover for ' + esc(book.t) +
        '" loading="lazy" decoding="async" width="400" height="600" class="sb-cover-image">'
      );
    }
    return (
      '<div class="sb-fallback">' +
      '<span class="sb-fallback__press">' + esc(book.p || "") + "</span>" +
      '<span class="sb-fallback__title">' + esc(book.t) + "</span>" +
      '<span class="sb-fallback__author">' + esc(book.a || "") + "</span>" +
      '<span class="visually-hidden">Typographic cover fallback; no cover asset is available.</span>' +
      "</div>"
    );
  }

  function card(book) {
    return (
      '<article class="sb-card">' +
      '<a class="sb-card__well" href="/books/' + esc(book.s) + '">' + coverMarkup(book) + "</a>" +
      '<div class="sb-card__meta">' +
      '<h4 class="sb-card__title"><a href="/books/' + esc(book.s) + '">' + esc(book.t) + "</a></h4>" +
      (book.a ? '<span class="sb-card__author">' + esc(book.a) + "</span>" : "") +
      "</div>" +
      '<div class="sb-card__foot"><span>' + esc(book.p || "Unknown press") + "</span><span>" +
      esc(book.y || "") + "</span></div>" +
      "</article>"
    );
  }

  function row(book, index) {
    return (
      '<a class="sb-index__row" href="/books/' + esc(book.s) + '">' +
      '<span class="sb-index__no">' + String(index).padStart(2, "0") + "</span>" +
      '<span class="sb-index__thumb"></span>' +
      '<div><a class="sb-index__title" href="/books/' + esc(book.s) + '">' + esc(book.t) + "</a>" +
      (book.a ? '<span class="sb-index__author">' + esc(book.a) + "</span>" : "") + "</div>" +
      '<span class="sb-index__press">' + esc(book.p || "") + "</span>" +
      '<span class="sb-index__year">' + esc(book.y || "") + "</span>" +
      '<span class="sb-index__formats">' + esc((book.f || []).join(", ")) + "</span>" +
      "</a>"
    );
  }

  function normalise(value) {
    return String(value || "").toLowerCase();
  }

  function matches(book, query) {
    if (!query) return true;
    var needle = normalise(query);
    var haystack = [book.t, book.a, book.p, (book.f || []).join(" "), (book.c || []).join(" "), book.i || ""]
      .join(" ")
      .toLowerCase();
    return haystack.indexOf(needle) !== -1;
  }

  function filterBooks(list, state) {
    return list.filter(function (book) {
      if (state.press && book.ps !== state.press) return false;
      if (state.format && (book.f || []).indexOf(state.format) === -1) return false;
      if (state.series && (book.c || []).indexOf(state.series) === -1) return false;
      return matches(book, state.q);
    });
  }

  function sortBooks(list, sort) {
    var copy = list.slice();
    copy.sort(function (a, b) {
      if (sort === "title") return normalise(a.t).localeCompare(normalise(b.t));
      if (sort === "author") return normalise(a.a).localeCompare(normalise(b.a));
      return normalise(b.y).localeCompare(normalise(a.y)) || normalise(a.t).localeCompare(normalise(b.t));
    });
    return copy;
  }

  function pager(total, page) {
    var pages = Math.max(Math.ceil(total / PAGE_SIZE), 1);
    if (pages <= 1) return "";
    var links = "";
    var start = Math.max(1, Math.min(page - 2, pages - 4));
    var end = Math.min(pages, start + 4);
    for (var number = start; number <= end; number++) {
      links +=
        number === page
          ? '<span class="sb-pager__page is-current" aria-current="page">' + number + "</span>"
          : '<a class="sb-pager__page" href="?page=' + number + '" data-page="' + number + '">' + number + "</a>";
    }
    return (
      '<nav id="catalog-pagination" class="sb-pager" aria-label="Catalogue pages">' +
      '<span class="sb-pager__step" aria-disabled="' + (page === 1) + '">← Previous</span>' +
      '<div class="sb-pager__pages">' + links + "</div>" +
      '<span class="sb-pager__step sb-pager__step--next" aria-disabled="' + (page === pages) + '">Next →</span>' +
      "</nav>"
    );
  }

  function renderBrowse(container, state) {
    var results = sortBooks(filterBooks(books, state), state.sort);
    var page = Math.min(state.page, Math.max(Math.ceil(results.length / PAGE_SIZE), 1));
    var slice = results.slice((page - 1) * PAGE_SIZE, page * PAGE_SIZE);

    container.innerHTML = slice.map(card).join("");

    var range = document.getElementById("results-range");
    if (range) {
      var from = results.length === 0 ? 0 : (page - 1) * PAGE_SIZE + 1;
      var to = Math.min(page * PAGE_SIZE, results.length);
      range.textContent = "Showing " + from + "–" + to + " of " + results.length + " books";
    }

    var old = document.getElementById("catalog-pagination");
    if (old) old.outerHTML = pager(results.length, page);
  }

  function browseState() {
    var value = function (id) {
      var el = document.getElementById(id);
      return el ? el.value : "";
    };
    return {
      q: value("browse-search"),
      press: value("filter-press"),
      format: value("filter-format"),
      series: value("filter-series"),
      sort: value("filter-sort") || "newest",
      page: 1
    };
  }

  function initBrowse() {
    var grid = document.getElementById("catalog-grid");
    if (!grid) return;
    var state = browseState();

    function update(event) {
      if (event && event.target && event.target.id === "browse-search") {
        state.q = event.target.value;
      } else if (event && event.target && event.target.id === "filter-press") {
        state.press = event.target.value;
      } else if (event && event.target && event.target.id === "filter-format") {
        state.format = event.target.value;
      } else if (event && event.target && event.target.id === "filter-series") {
        state.series = event.target.value;
      } else if (event && event.target && event.target.id === "filter-sort") {
        state.sort = event.target.value;
      }
      state.page = 1;
      renderBrowse(grid, state);
    }

    ["browse-search", "filter-press", "filter-format", "filter-series", "filter-sort"].forEach(function (id) {
      var el = document.getElementById(id);
      if (!el) return;
      el.addEventListener(el.tagName === "INPUT" ? "input" : "change", update);
    });

    document.addEventListener("click", function (event) {
      var link = event.target.closest("[data-page]");
      if (!link) return;
      event.preventDefault();
      state.page = parseInt(link.getAttribute("data-page"), 10) || 1;
      renderBrowse(grid, state);
      window.scrollTo({ top: grid.offsetTop - 80, behavior: "smooth" });
    });

    loadIndex().then(function () { renderBrowse(grid, state); });
  }

  function initSearch() {
    var body = document.getElementById("search-results-body");
    var input = document.getElementById("catalog-search-input");
    if (!body || !input) return;

    function draw() {
      var results = filterBooks(books, { q: input.value });
      body.innerHTML = results.slice(0, 100).map(card).join("");
      var empty = document.getElementById("search-empty");
      if (empty) empty.hidden = results.length !== 0;
      var range = document.getElementById("search-count");
      if (range) range.textContent = results.length + " found";
    }

    input.addEventListener("input", draw);
    loadIndex().then(draw);
  }

  document.addEventListener("DOMContentLoaded", function () {
    initBrowse();
    initSearch();
  });

  if (typeof module !== "undefined" && module.exports) {
    module.exports = {
      decodeCatalog: decodeCatalog,
      filterBooks: filterBooks,
      sortBooks: sortBooks
    };
  }
})();
