// Keyboard shortcuts for the dashboard: the TUI's keys, where it has them.
// No framework; the page works without this file, just without keys.
(function () {
  "use strict";

  // Pages style themselves for the script being here: a draft's body shows
  // as text to click, not as a box to type in.
  document.documentElement.classList.add("js");
  // And for the key that sends: Cmd-Enter on a Mac, Ctrl-Enter elsewhere.
  if (/Mac|iP/.test(navigator.platform)) document.documentElement.classList.add("mac");

  const page = document.body.dataset.page;
  const help = document.getElementById("help");
  const notice = document.getElementById("notice");
  const RERUN_HINT = "r reviews the selected PR now";

  // Lists you move in: the index's two lists, or a PR page's drafts and the
  // review threads under them.
  let focus = 0;
  // The selected row in each list, by what it's about (a PR's key, a
  // draft's id or a thread's), so a refresh that reorders the rows keeps
  // it; none until you move.
  const selected = [];
  // The comment you clicked in the selected thread, or in one shown in the
  // selected draft: the row it's in, by `idOf`, and its id. `o` opens it.
  let comment = null;
  // The index's groups, or a PR page's resolved threads, that j/k opened by
  // moving into them folded, by id. Each folds again once the selection
  // leaves it; neither the opening nor the folding is a choice, so neither is
  // remembered.
  const peeked = new Set();

  function lists() {
    if (page === "index") return Array.from(document.querySelectorAll(".list"));
    if (page === "queue") {
      const queue = document.querySelector("#queue ol.queue");
      return queue ? [queue] : [];
    }
    if (page === "label") {
      const group = document.getElementById("group");
      return group ? [group] : [];
    }
    if (page === "groups") {
      const groups = document.getElementById("groups");
      return groups ? [groups] : [];
    }
    return page === "pr" ? [document.querySelector("main")] : [];
  }

  // The threads that are rows of a PR's page: those under the drafts, and, in
  // the files view, those in the diff. One shown in a draft's card is part of
  // it, and the preview's aren't to select.
  const threadAt = (el) => (el.closest(".draft, #pv") ? null : el.closest("#threads .thread, #drafts .thread"));

  // The rows you can move to: a folded part of a box's are skipped (j/k open
  // one to move into it; see moveBy), and so are a folded box's, whose own
  // row stays. A thread in the diff is under the drafts too, so it's a row only
  // while a click has it selected: the keys stop once at each.
  function rows(list) {
    const rowsOf =
      page === "index" || page === "queue" || page === "label" || page === "groups"
        ? "[data-row]"
        : "#drafts .draft, #threads .thread, #drafts .thread";
    const all = list.querySelectorAll(rowsOf);
    return Array.from(all).filter(function (row) {
      // The other tab's rows are hidden, but still its list to come back to.
      if (page === "index") return !row.closest("details:not([open]), .lgroup.folded > .lmembers");
      if (row.matches("#drafts .thread") && !(threadAt(row) && idOf(row) === selected[0])) return false;
      // One in a closed <details> still has an offsetParent in some browsers.
      return row.offsetParent !== null && !row.closest("details:not([open])");
    });
  }

  // A box of PRs, a group's or the ungrouped, folds by its class, its row
  // staying; each part at the end of the ungrouped's is a <details>.
  function isOpen(group) {
    return group.matches("details") ? group.open : !group.classList.contains("folded");
  }
  function setOpen(group, open) {
    if (group.matches("details")) {
      group.open = open;
      return;
    }
    group.classList.toggle("folded", !open);
    const button = group.querySelector(".gfold");
    if (button) button.setAttribute("aria-expanded", String(open));
  }

  // What a group's keys act on: the selected group row on the index or in
  // the table of groups, the page's actions on a group's page, or null.
  function groupRow() {
    if (page === "label") return document.getElementById("lb-acts");
    const row = (page === "index" || page === "groups") && currentRow();
    return row && row.matches("[data-group]") ? row : null;
  }

  // The rows Copy for Slack takes, in page order: the index's groups, in
  // either tab, and each tab's ungrouped PRs.
  const copyRows = () => Array.from(document.querySelectorAll("#panes [data-copy]"));

  function idOf(row) {
    // The diff and the list under the drafts may both have a thread.
    if (row.dataset.thread) return (row.closest("#threads") ? "thread:" : "inline:") + row.dataset.thread;
    return row.dataset.key || row.id;
  }

  // The element of the comment you clicked, while its row is selected and
  // still has it.
  function currentComment() {
    const row = comment && currentRow();
    if (!row || idOf(row) !== comment.row) return null;
    return row.querySelector('[data-comment="' + CSS.escape(comment.id) + '"]');
  }

  // Where list i's selected row is among its rows, or -1.
  function indexIn(all, i) {
    if (selected[i] === undefined) return -1;
    return all.findIndex(function (row) {
      return idOf(row) === selected[i];
    });
  }

  function position(list, i) {
    return indexIn(rows(list), i);
  }

  function currentRow() {
    const list = lists()[focus];
    if (!list) return null;
    return rows(list)[position(list, focus)] || null;
  }

  // Folds each group motion opened that the selection has left. Switching
  // tabs leaves the other list's alone, so its selection is there to come
  // back to.
  function refold() {
    // The preview hides the selection, which comes back as it closes.
    if (page === "pr" && previewPart()) return;
    const list = lists()[focus];
    const row = currentRow();
    peeked.forEach(function (id) {
      const group = document.getElementById(id);
      if (group && list && !list.contains(group)) return;
      if (group && row && group.contains(row)) return;
      if (group) setOpen(group, false);
      peeked.delete(id);
      unfolded.delete(id);
    });
  }

  // The group row a click selected, not the keys: its actions show only
  // while the mouse is on it, as you were pointing, or they'd stay after it.
  let clicked = null;

  function draw(scroll) {
    if (page === "index" || page === "pr") refold();
    lists().forEach(function (list, i) {
      list.classList.toggle("focused", i === focus && page === "index");
      const all = rows(list);
      const at = indexIn(all, i);
      // A row that's gone, or folded away, leaves nothing selected.
      if (at < 0) selected[i] = undefined;
      list.querySelectorAll(".selected").forEach(function (row) {
        row.classList.remove("selected", "clicked");
      });
      if (i === focus && at >= 0) {
        all[at].classList.add("selected");
        if (idOf(all[at]) === clicked) all[at].classList.add("clicked");
      }
    });
    // Once the selection has left it, keys that bring it back show them.
    if (!selected.includes(clicked)) clicked = null;
    const row = currentRow();
    if (comment && comment.row !== selected[focus]) comment = null;
    const at = currentComment();
    if (at) at.classList.add("selected");
    if (page === "pr") markInOutline(row && row.matches(".draft") ? row : null);
    if (row && scroll) row.scrollIntoView({ block: "nearest" });
  }

  // Marks the selected draft `card` in Your review's list, and as the mark
  // moves, scrolls that list alone to show it.
  function markInOutline(card) {
    const list = document.querySelector("#review-bar .outline");
    if (!list) return;
    const link = card && list.querySelector('a[href="#' + card.id + '"]');
    const was = list.querySelector("a[aria-current]");
    if (link === was) return;
    if (was) was.removeAttribute("aria-current");
    if (!link) return;
    link.setAttribute("aria-current", "true");
    const line = link.parentElement.getBoundingClientRect();
    const box = list.getBoundingClientRect();
    if (line.top < box.top) list.scrollTop -= box.top - line.top;
    else if (line.bottom > box.bottom) list.scrollTop += line.bottom - box.bottom;
  }

  function moveTo(target) {
    const list = lists()[focus];
    if (!list) return;
    const all = rows(list);
    if (all.length === 0) return;
    selected[focus] = idOf(all[Math.max(0, Math.min(target, all.length - 1))]);
    clicked = null;
    comment = null;
    // Moving on leaves a Copy that c focused, or a `.claude` hold's chip or
    // the resolved threads' summary that a click focused, so Enter acts on
    // the row rather than pressing it again.
    const active = document.activeElement;
    if (active && (active.matches("button[data-copy], button[data-hold-toggle], #threads-resolved > summary") || popover(active))) active.blur();
    draw(true);
  }

  // Whether a decision on draft `id` is on its way to the server, or waits
  // to be.
  function deciding(id) {
    return [asking].concat(waiting).some((ask) => ask && ask.id === id && !isEdit(ask.path));
  }
  // Selects the next draft you haven't decided, or the first, once there's
  // none further on; the selection stays where it is when none is left.
  function toNextUndecided() {
    const list = lists()[focus];
    if (!list) return;
    const all = rows(list);
    const left = (row) => row.matches(".draft.pending") && !deciding(row.id);
    const next = all.slice(position(list, focus) + 1).find(left) || all.find(left);
    if (next) moveTo(all.indexOf(next));
  }

  function moveBy(delta) {
    const list = lists()[focus];
    if (!list) return;
    const at = position(list, focus);
    // Onto a folded group opens it, for now, to move into its nearest row:
    // its first going down, its last going up.
    if (page === "index" && at >= 0) {
      const every = Array.from(list.querySelectorAll("[data-row]")).filter(function (row) {
        return !row.closest(".lgroup.folded > .lmembers");
      });
      const next = every[every.indexOf(rows(list)[at]) + delta];
      const group = next && next.closest("details.grp[id]");
      if (group && !group.open) {
        group.open = true;
        peeked.add(group.id);
        moveTo(rows(list).indexOf(next));
        return;
      }
    }
    if (page === "pr" && delta === 1 && at === rows(list).length - 1) openResolved();
    moveTo(at < 0 ? 0 : at + delta);
  }

  // A PR page's resolved threads, last on it and folded. Going down from the
  // last row opens them, for as long as the selection is among them.
  const RESOLVED = "threads-resolved";
  function openResolved() {
    const resolved = document.getElementById(RESOLVED);
    if (!resolved || resolved.open) return;
    resolved.open = true;
    peeked.add(RESOLVED);
    // Before its toggle event says so, for a reread that comes first.
    unfolded.add(RESOLVED);
  }
  if (page === "pr") {
    // One you fold or unfold yourself stays as you left it.
    document.addEventListener("click", function (e) {
      if (e.target.closest("#" + RESOLVED + " > summary")) peeked.delete(RESOLVED);
    });
    document.addEventListener(
      "toggle",
      function (e) {
        if (e.target.id === RESOLVED) draw(false);
      },
      true,
    );
  }

  // A sticky notice stays until the next key or click, rather than 4s: it
  // carries what a skipped confirm card would have said.
  function say(text, sticky) {
    notice.textContent = text;
    notice.hidden = false;
    say.sticky = Boolean(sticky);
    clearTimeout(say.timer);
    if (!sticky) {
      say.timer = setTimeout(function () {
        notice.hidden = true;
      }, 4000);
    }
  }
  function dismissSticky(e) {
    // onKey ignores these keys, so they mustn't hide a notice unread.
    if (e.type === "keydown" && (e.repeat || Date.now() - shown < SETTLE_MS)) return;
    // Nor may the keys that get to a link in it, and press it.
    const link = notice.querySelector("a");
    if (/^(Shift|Control|Alt|Meta)$/.test(e.key)) return;
    if (link && e.key === (notice.contains(e.target) ? "Enter" : "Tab")) return;
    if (say.sticky) {
      say.sticky = false;
      notice.hidden = true;
    }
  }
  document.addEventListener("keydown", dismissSticky, true);
  document.addEventListener("click", dismissSticky, true);

  function go(href) {
    if (href) window.location.href = href;
  }

  // Opens on GitHub what's selected: a list's PR, or on a PR's page the
  // comment you clicked, the thread's first or the one a draft was posted
  // as, else the PR. The address is the server's, made from the PR's key or
  // given by GitHub for the comment, and opens as a link out does.
  function openOnGitHub() {
    const at = currentComment() || currentRow();
    const whole = page === "pr" && document.getElementById("pr-actions");
    const url = (at && at.dataset.github) || (whole && whole.dataset.github) || "";
    if (url.startsWith("https://github.com/")) window.open(url, "_blank", "noopener,noreferrer");
    else say("Select a PR first; o opens it on GitHub");
  }

  // Whether `target` is a field you type in or pick from, whose keys are its
  // own.
  function inTextField(target) {
    if (target.tagName === "INPUT") return !/^(checkbox|radio|button|submit)$/.test(target.type);
    return target.isContentEditable || /^(TEXTAREA|SELECT)$/.test(target.tagName);
  }

  // Whether a box in `root` holds text you typed that isn't saved or sent. The
  // paste box's textarea is hidden and filled late, so its editor is read.
  function hasUnsavedText(root) {
    return (
      Array.from(root.querySelectorAll('textarea:not([hidden]), input[type="text"], input:not([type])')).some(
        (box) => box.value !== box.defaultValue,
      ) || Array.from(root.querySelectorAll(EDITOR)).some((editor) => !isBlank(editor))
    );
  }
  // Whether to leave what's typed in `root` rather than cancel it by a key,
  // which could be a slip; says so if it does.
  function keepsTyped(root) {
    if (!hasUnsavedText(root)) return false;
    say("That would drop what you typed: press the Cancel button if you mean to");
    return true;
  }

  // What r, x, c and i act on: the selected row on the index, the PR itself
  // on a PR page.
  function subject() {
    return page === "index" || page === "label" ? currentRow() : document.getElementById("pr-actions");
  }

  // A key held down, or typed just as the page opened or came to the
  // front, does nothing, so typing ahead ("yyyy") can't confirm. The server
  // keeps other sites from opening pages here; this catches keys meant for
  // whatever was in front before.
  const SETTLE_MS = 500;
  let shown = document.visibilityState === "visible" ? Date.now() : Infinity;
  document.addEventListener("visibilitychange", function () {
    shown = document.visibilityState === "visible" ? Date.now() : Infinity;
  });
  window.addEventListener("focus", function () {
    shown = Date.now();
  });

  // A confirm page's card, opened over the page you asked from: only by
  // your own click or key here, since it's this page's script that fetches
  // it. Keys settle again when it opens, and its form posts as the page's
  // would. Without the script, links go to the confirm page itself.
  const dialog = document.getElementById("dialog");
  // By class: extensions such as Grammarly insert their own elements first.
  function dialogPopup() {
    return dialog.querySelector(":scope > .popup");
  }
  // Only the latest ask opens: a slow answer to an earlier r or click
  // mustn't open over, or instead of, the one you asked for last.
  let asked = 0;
  // Where focus was before, to go back to.
  let opener = null;

  function dialogOpen() {
    return dialog && !dialog.hidden;
  }

  // While it's open the page behind takes no focus, so Tab can't reach its
  // buttons and Enter can't press them. `over` is what's open: the dialog,
  // or the help.
  function behind(inert, over) {
    const front = over || dialog;
    Array.from(document.body.children).forEach(function (el) {
      if (el !== front && el !== notice) el.inert = inert;
    });
  }

  // A card marked data-direct (confirm_local_actions off) has its form posted
  // here as the button would, token and Origin included; one at a time.
  let acting = false;
  const NOTICE_KEY = "sanic-notice";

  function errorText(answer, status) {
    const error = answer.querySelector("pre.error");
    return error ? error.textContent : "status " + status;
  }

  function act(form, from) {
    acting = true;
    say("Working on it…");
    send(
      form,
      new FormData(form),
      function (resp, answer) {
        acting = false;
        if (!resp.ok) {
          say(errorText(answer, resp.status), true);
          return;
        }
        // A result, or a question asked again: shown as a card.
        const card = answer.querySelector(".cf");
        if (card) {
          notice.hidden = true;
          showCard(card);
          opener = from;
        } else {
          say("Done; reload the page to see it.", true);
        }
      },
      function (err) {
        acting = false;
        say("That failed (" + err.message + "); reload the page to see why.", true);
      },
      function () {
        // Stored only on a redirect, so a failure leaves no false "done".
        try {
          if (form.dataset.notice) window.sessionStorage.setItem(NOTICE_KEY, form.dataset.notice);
        } catch (err) {
          // Without storage, the page is just as it is.
        }
      }
    );
  }

  // A notice an action left for the page it went to, shown once.
  try {
    const saved = window.sessionStorage.getItem(NOTICE_KEY);
    if (saved) {
      window.sessionStorage.removeItem(NOTICE_KEY);
      say(saved, true);
    }
  } catch (err) {
    // No storage, no notice.
  }

  // On the index or in the table of groups, an element of a group's row (its
  // actions included), whose actions that lead away land with a push, so
  // Back comes back to it.
  function fromGroupRow(el) {
    return (page === "index" || page === "groups") && Boolean(el && el.closest && el.closest("[data-group]"));
  }

  // `settled`: a key onKey has checked, or a click after the page settled.
  // An unsettled click opens the card instead of acting. `row`: the group
  // row it was started from, if any; its card is marked so its answer
  // lands with a push.
  function openDialog(href, settled, row) {
    if (acting) {
      say("Still working on the last one…");
      return;
    }
    const ask = ++asked;
    const from = document.activeElement;
    fetch(href, { credentials: "same-origin" })
      .then(function (resp) {
        if (!resp.ok) throw new Error(String(resp.status));
        return resp.text();
      })
      .then(function (text) {
        if (ask !== asked || dialogOpen()) return;
        const card = new DOMParser().parseFromString(text, "text/html").querySelector(".cf");
        if (!card) {
          go(href);
          return;
        }
        if (fromGroupRow(row)) card.dataset.fromRow = "";
        // Acts only on a card fetched here, and only if the page wasn't
        // refocused meanwhile.
        const form = card.querySelector("form#confirm");
        if (
          settled &&
          !acting &&
          Date.now() - shown >= SETTLE_MS &&
          form &&
          form.hasAttribute("data-direct")
        ) {
          toIndex(card);
          act(form, from);
          return;
        }
        showCard(card);
        opener = from;
      })
      .catch(function (err) {
        if (ask === asked) say("That failed (" + err.message + "); reload the page to see why.");
      });
  }

  // Confirmed from the index, it comes back to the index, filtered as
  // it is.
  function toIndex(card) {
    const next = card.querySelector('input[name="next"]');
    if (next && page === "index") {
      next.value = "index";
      const back = document.createElement("input");
      back.type = "hidden";
      back.name = "back";
      back.value = window.location.pathname + window.location.search;
      next.after(back);
    }
  }

  function showCard(card) {
    toIndex(card);
    // A card that arrives while the help is open closes it, so the help's
    // keys, which reach the browser unsettled, can't press the card's.
    if (!help.hidden) closeHelp();
    const popup = dialogPopup();
    popup.replaceChildren(document.importNode(card, true));
    homeLinks(popup);
    setupIntake(popup);
    dialog.hidden = false;
    behind(true);
    shown = Date.now();
    sendOnce(dialog.querySelector("#confirm"));
    // Focus is on the card, not a button, so a stray Enter or Space presses
    // nothing; a card that asks for text starts in its box, where y is a letter.
    popup.tabIndex = -1;
    const field = popup.querySelector("[autofocus]");
    (field || popup).focus();
  }

  // Sends `form` itself so the page it leads to replaces this one in
  // history: a plain post would add it, and Back would land here.
  function send(form, data, answered, failed, landed) {
    // data-limit-ms (the paste cards, Refresh now): give up a little after
    // the server would, so no answer is a failure, not a button that stays
    // grey or goes on saying it's refreshing.
    const limit = Number(form.dataset.limitMs);
    const control = limit > 0 ? new AbortController() : null;
    const timer = control && setTimeout(() => control.abort(), limit + 10000);
    fetch(form.action, {
      method: "POST",
      credentials: "same-origin",
      body: new URLSearchParams(data),
      signal: control ? control.signal : undefined,
    })
      .then(function (resp) {
        if (resp.redirected) {
          // A draft redrawn meanwhile has its note in a new form for the same.
          const action = form.getAttribute("action");
          [form].concat(Array.from(document.querySelectorAll("form[data-in-place]"))).forEach(function (f) {
            if (f.getAttribute("action") === action) f.dataset.landed = "true";
          });
          if (landed) landed();
          follow(resp.url, form);
          return;
        }
        return resp.text().then(function (text) {
          answered(resp, new DOMParser().parseFromString(text, "text/html"));
        });
      })
      .catch(failed)
      .finally(() => clearTimeout(timer));
  }

  // Back to this page reloads it, keeping your place; a replace would only
  // scroll. `Response.url` drops the redirect's #draft-N, so it's the form's.
  // An action started from a group's row on the index pushes where it lands
  // instead, so Back comes back to the index.
  function follow(url, form) {
    const to = new URL(url);
    const here = window.location;
    if (to.pathname === here.pathname && to.search === here.search) {
      // A reload restores controls' state, disabled and typed-in included.
      unspend(form);
      form.reset();
      here.reload();
      return;
    }
    const article = to.pathname === here.pathname && form.closest("article[id]");
    if (article) to.hash = article.id;
    // One that comes back to the index, like a clear, has nowhere to go Back to.
    const away = to.pathname !== here.pathname;
    if (away && (fromGroupRow(form) || form.closest(".cf[data-from-row]"))) here.assign(to.href);
    else here.replace(to.href);
  }

  // An error page's title and why, for a notice.
  function trouble(resp, answer) {
    const title = answer.querySelector("h1");
    const why = title ? answer.querySelector("pre.error, p.error") : answer.body;
    return (
      (title ? title.textContent : String(resp.status)) +
      (why && why.textContent.trim() ? ": " + why.textContent.trim().slice(0, 300) : "")
    );
  }

  function failed(err) {
    say("That failed (" + err.message + "); reload the page to see why.");
  }

  function sendFromDialog(e) {
    const form = e.target;
    // Asked whether to post against the older commit, over the drafts: the
    // preview it goes on to takes their place, as any does.
    if (!e.defaultPrevented && form.method === "get" && /\/preview$/.test(form.action) && reviewBar()) {
      e.preventDefault();
      const to = form.action + "?" + new URLSearchParams(new FormData(form));
      closeDialog();
      askPreview(to);
      return;
    }
    if (e.defaultPrevented || form.method !== "post") return;
    e.preventDefault();
    // The paste cards say what they're waiting for. Whatever goes wrong, they
    // stay, with what was typed, and offer the button again.
    const intake = Boolean(form.closest(INTAKE));
    const working = intake ? form.dataset.working : "";
    send(
      form,
      new FormData(form, e.submitter),
      function (resp, answer) {
        if (working) unsay(working);
        const card = answer.querySelector(".cf");
        // Closed, or another opened, while it was sent: don't bring it back.
        const current = form.isConnected;
        // A refusal's card has no box for what you typed in this one.
        const refused = current && !resp.ok && hasUnsavedText(dialogPopup());
        if (card && !refused) {
          if (current) {
            showCard(card);
            dialog.dataset.result = "true";
          } else say(card.querySelector("h1").textContent);
          return;
        }
        if (intake && current) {
          stay(form, trouble(resp, answer));
          return;
        }
        // Text typed in the card stays, to send again.
        if (refused) unspend(form);
        else if (current) closeDialog();
        say(trouble(resp, answer));
      },
      function (err) {
        if (working) unsay(working);
        if (intake && form.isConnected) {
          const timedOut = err.name === "AbortError";
          stay(
            form,
            timedOut
              ? "GitHub didn't answer in time; try again."
              : "That failed (" + err.message + "); try again."
          );
          return;
        }
        // It may have been sent all the same, so text typed in the card stays
        // only to copy.
        if (form.isConnected && !hasUnsavedText(dialogPopup())) closeDialog();
        failed(err);
      }
    );
  }

  // A paste card that couldn't get its answer: the card and what was typed
  // stay, the button is usable again, and the card and the notice say why.
  function stay(form, text) {
    unspend(form);
    const card = form.closest(INTAKE);
    if (card && card.dataset.intake === "preview") recount(card);
    intakeLine(form, text, true);
    say(text);
  }

  // Takes down the notice that says `text`, once what it said is over.
  function unsay(text) {
    if (notice.textContent !== text) return;
    notice.hidden = true;
    say.sticky = false;
  }

  // A data-in-place form outside the dialog: on a confirm page its answer
  // takes the page's place, and an error leaves the form to send again.
  function sendInPlace(e) {
    const form = e.target;
    if (e.defaultPrevented || !form.matches("form[data-in-place]") || form.closest("#dialog")) {
      return;
    }
    e.preventDefault();
    const data = new FormData(form, e.submitter);
    // data-working: a form that may take a while and is safe to send again
    // (the top bar's Review any PR): say so while it runs, keep the notice
    // and the typed text on an error, and offer it again if it never got an
    // answer.
    const working = form.dataset.working;
    if (working && typeof data.get("pr") === "string") data.set("pr", data.get("pr").trim());
    if (spend(form)) return;
    if (working) say(working, true);
    send(
      form,
      data,
      function (resp, answer) {
        const main = document.querySelector("main");
        const theirs = answer.querySelector("main");
        if (resp.ok && page === "confirm" && main && theirs && !working) {
          main.replaceChildren.apply(
            main,
            Array.from(theirs.childNodes).map(function (node) {
              return document.importNode(node, true);
            })
          );
          document.title = answer.title;
          homeLinks(main);
          shown = Date.now();
          const field = main.querySelector("[autofocus]");
          if (field) field.focus();
          return;
        }
        unspend(form);
        say(trouble(resp, answer), Boolean(working));
        const box = working && form.querySelector("input[name=pr]");
        if (box) box.focus();
      },
      // It may have been sent all the same, so it isn't offered again,
      // unless sending it again is harmless.
      function (err) {
        if (working) unspend(form);
        failed(err);
      }
    );
  }

  function closeDialog() {
    delete dialog.dataset.result;
    dialog.hidden = true;
    dialogPopup().replaceChildren();
    behind(false);
    if (opener && opener.isConnected) opener.focus();
    opener = null;
  }

  // Wide windows lay the facets out as open sections in a column; only
  // the recency window's chip and the tab line's window menus, and narrow
  // windows' facets, are dropdowns.
  const wide = window.matchMedia("(width > 1000px)");
  const dropdown = () => (wide.matches ? "details#fwindow, details.wmenu" : "details.fdd, details#fwindow, details.wmenu");

  // The help takes the focus as it opens, so the arrows, Page Up/Down and
  // Space scroll it, and gives it back to what had it as it closes. The page
  // behind takes no focus meanwhile, so Tab can't leave the help for a
  // button the keys would then press.
  let helpOpener = null;
  function openHelp() {
    helpOpener = document.activeElement;
    help.hidden = false;
    behind(true, help);
    help.querySelector(".popup").focus();
  }
  function closeHelp() {
    help.hidden = true;
    behind(false, help);
    if (helpOpener && helpOpener !== document.body && helpOpener.isConnected) helpOpener.focus();
    else if (help.contains(document.activeElement)) document.activeElement.blur();
    helpOpener = null;
  }

  // Its close button, or a click on the backdrop around it, closes the help
  // as Esc does. A click whose press began in the popup, as a text
  // selection dragged out of it does, lands on the backdrop but isn't one.
  let pressedOnBackdrop = false;
  help.addEventListener("mousedown", function (e) {
    pressedOnBackdrop = e.target === help;
  });
  help.addEventListener("click", function (e) {
    const outside = e.target === help && pressedOnBackdrop;
    pressedOnBackdrop = false;
    if (outside || e.target.closest("[data-close-help]")) {
      e.preventDefault();
      closeHelp();
    }
  });

  function onKey(e) {
    // The open help takes ?, Esc and q to close it, and leaves every other
    // key to the browser, held or not, so they scroll it.
    if (!help.hidden) {
      const closes = e.key === "?" || e.key === "Escape" || e.key === "q";
      if (closes && !e.repeat && !(e.ctrlKey || e.metaKey || e.altKey)) {
        closeHelp();
        e.preventDefault();
      }
      return;
    }
    // Esc closes an open dropdown and gives its button the focus; a click
    // blurs the button, so with focus elsewhere it closes the open one.
    if (e.key === "Escape" && e.target instanceof Element) {
      // Only a shown one: the other tab's window menu may be open but hidden.
      const shownOpen = () =>
        Array.from(document.querySelectorAll(":is(" + dropdown() + ")[open]")).find(function (dd) {
          return dd.getClientRects().length > 0;
        });
      const dd = e.target.closest(dropdown()) || (inTextField(e.target) ? null : shownOpen());
      if (dd && dd.open) {
        e.preventDefault();
        dd.open = false;
        dd.querySelector("summary").focus();
        return;
      }
    }
    // Ctrl/Cmd-Enter sends whatever you're in: a box's text, an open card,
    // or your review, a step at a time. On a list's page it's the browser's.
    if (e.key === "Enter" && (e.ctrlKey || e.metaKey) && !e.altKey && !e.shiftKey) {
      const box = inTextField(e.target);
      const card = dialogOpen() ? dialog : page === "confirm" && document;
      if (!box && !card && !reviewBar()) return;
      e.preventDefault();
      if (e.repeat || Date.now() - shown < SETTLE_MS) return;
      if (box) sendBox(e.target);
      else if (card) confirmIn(card);
      else if (previewPart()) postPreview();
      else startPreview(true);
      return;
    }
    // Keys typed into a box act on nothing, so they needn't settle: the
    // Agent card's box, focused as it opens, keeps its first letters.
    if (inTextField(e.target)) {
      // Esc leaves a draft's text box, which saves it, and the filter's,
      // which a search box would otherwise empty.
      if (e.key === "Escape" && !e.repeat) {
        if (e.target.type === "search") e.preventDefault();
        e.target.blur();
      }
      return;
    }
    // The filter's boxes take their own keys, Tab and Space among them;
    // Esc goes back to the lists.
    if (e.target.closest && e.target.closest("#filter")) {
      if (e.key === "Escape") {
        e.target.blur();
        e.preventDefault();
      }
      return;
    }
    // A `.claude` warning's list, focused, scrolls by the keys that would
    // move the selection, held down or not, in a dialog too: scrolling
    // acts on nothing, so it needn't settle.
    const SCROLLS = ["ArrowUp", "ArrowDown", "PageUp", "PageDown", "Home", "End", " "];
    if (SCROLLS.includes(e.key) && e.target.closest && e.target.closest(".claudehold ul")) return;
    // Not even the browser's own handling, like Space ticking a box.
    if (e.repeat || Date.now() - shown < SETTLE_MS) {
      e.preventDefault();
      return;
    }
    if (e.ctrlKey || e.metaKey || e.altKey) return;
    // An open dialog takes every key but the ones that move between and
    // press its buttons.
    if (dialogOpen()) {
      if (e.key === "y") confirmIn(dialog);
      else if (e.key === "Escape" || e.key === "q" || e.key === "n") {
        if (!keepsTyped(dialogPopup())) closeDialog();
      }
      else if (e.key === "Tab") return;
      else if (e.key === "Enter" || e.key === " ") {
        // They press only the button you've moved to.
        if (e.target.closest("#dialog a, #dialog button")) return;
        // Space ticks the preview's boxes.
        if (e.key === " " && e.target.matches(".cf[data-intake] input[type=checkbox]")) return;
      }
      e.preventDefault();
      return;
    }
    // The notifications' choices, on the settings page, move by the arrows,
    // which select nothing else there. Radios elsewhere don't: on a PR's page
    // a pick is saved as it changes, and the arrows go on to the next draft.
    if (/^Arrow/.test(e.key) && e.target.closest && e.target.closest("#notify-modes")) return;
    if (page === "confirm") {
      const cancel = document.getElementById("cancel");
      if (e.key === "y" && document.getElementById("confirm")) confirmIn(document);
      else if (e.key === "Escape" || e.key === "q" || e.key === "n") {
        if (!keepsTyped(document.querySelector("main"))) go(cancel && cancel.href);
      } else if (e.key === "?") openHelp();
      else if (e.key === "b" && document.getElementById("paste-batch")) {
        if (!keepsTyped(document.querySelector("main"))) go("/intake");
      } else if (e.key === "/" && document.getElementById("review-any-pr")) {
        document.getElementById("review-any-pr").focus();
        document.getElementById("review-any-pr").select();
      } else return;
      e.preventDefault();
      return;
    }
    // Esc closes a popover that v, d or Tab opened.
    if (e.key === "Escape" && popover(document.activeElement)) {
      document.activeElement.blur();
      e.preventDefault();
      return;
    }
    // Enter on a verdict would press the bar's first button.
    if (e.key === "Enter" && e.target.matches('#review-bar input[name="event"]')) {
      e.preventDefault();
      return;
    }
    // The preview, in the drafts' place, takes the keys its own page does,
    // and the verdict's: none may reach the drafts behind it.
    if (previewPart()) {
      if (e.key === "y") postPreview();
      else if (e.key === "Escape" || e.key === "q" || e.key === "n") closePreview();
      else if (/^[123]$/.test(e.key)) pickVerdict(Number(e.key));
      else if (e.key === "?") openHelp();
      else if (e.key === "/" && reviewAny) {
        reviewAny.focus();
        reviewAny.select();
      } else return;
      e.preventDefault();
      return;
    }
    switch (e.key) {
      case "?":
        openHelp();
        break;
      case "1":
      case "2":
      case "3":
        if (!pickVerdict(Number(e.key))) return;
        break;
      case "F": {
        // Refresh now, from the top bar's button.
        const form = document.getElementById("refresh-now");
        if (!form) return;
        form.requestSubmit();
        break;
      }
      case "h":
      case "l":
      case "ArrowLeft":
      case "ArrowRight": {
        // Fold or unfold the selected group of PRs; from one of its PRs,
        // folding selects the group's row.
        if (page !== "index") return;
        const row = currentRow();
        const group = row && row.closest(".lgroup");
        const open = e.key === "l" || e.key === "ArrowRight";
        if (!group || (open && !groupHeader(row))) {
          if (e.key === "h" || e.key === "l") say("h and l fold and unfold the selected group");
          else return;
          break;
        }
        if (!open) selected[focus] = idOf(headerOf(group));
        setOpen(group, open);
        recordGroup(group, open);
        draw(true);
        break;
      }
      case "Escape": {
        // A result card's way back.
        const back = document.querySelector("main .cf #cancel");
        if (back) {
          go(back.href);
          break;
        }
        // An open More menu closes, its button keeping the focus it had.
        const more = Array.from(document.querySelectorAll("details.more[open]")).find(function (menu) {
          return menu.getClientRects().length > 0;
        });
        if (more) {
          more.open = false;
          if (more.contains(document.activeElement)) more.querySelector("summary").focus();
          break;
        }
        // Nothing else takes it: Esc clears the selected row, on the index,
        // a group's page and the table of groups. The selection lives only
        // here, so a refresh doesn't bring it back.
        if ((page === "index" || page === "label" || page === "groups") && currentRow()) {
          selected[focus] = undefined;
          draw(false);
          break;
        }
        // On a PR's page it stops a preview on its way, or goes back as q does.
        if (page === "pr") {
          if (preview.loading) closePreview();
          else go(indexHref());
          break;
        }
        return;
      }
      case "q":
        if (page === "index") say("q goes back from other pages; close the tab to leave");
        else go(indexHref());
        break;
      case "Tab": {
        // To a notice's link first, which is last on the page, and out of
        // reach where Tab goes between the lists.
        const link = !notice.hidden && notice.querySelector("a");
        if (link && e.target === document.body) {
          link.focus();
          break;
        }
        const n = lists().length;
        if (page !== "index" || n === 0) return;
        // From the box's buttons it goes on to the next, as it does from
        // the box.
        if (e.target.closest("#review-any")) return;
        if (popover(document.activeElement)) document.activeElement.blur();
        setTab((focus + (e.shiftKey ? n - 1 : 1)) % n);
        break;
      }
      case "j":
      case "ArrowDown":
        moveBy(1);
        break;
      case "k":
      case "ArrowUp":
        moveBy(-1);
        break;
      case "g":
      case "Home":
        moveTo(0);
        break;
      case "G":
      case "End":
        moveTo(Infinity);
        break;
      case "Enter": {
        // A lead d focused that's a `.claude` hold's chip: Enter opens or
        // folds the warning, as a click on the chip does.
        const chip = e.target.matches && e.target.matches(".pp") && e.target.querySelector("button[data-hold-toggle]");
        if (chip) {
          chip.click();
          break;
        }
        const row = currentRow();
        // A group's row folds or unfolds, as by a click, from its bar too,
        // which d focuses. On its name Enter is a click already: rowClick.
        const onBar = e.target.matches(".lbb") && Boolean(row) && row.contains(e.target);
        if (groupHeader(row) && (onBar || e.target === document.body)) {
          toggleGroup(row);
          draw(false);
          break;
        }
        if (!row || e.target !== document.body) return;
        if (page === "pr") editDraft(row);
        else go(row.dataset.href);
        break;
      }
      case "o":
        if (lists().length === 0) return;
        openOnGitHub();
        break;
      case "z": {
        if (page !== "index") return;
        const row = currentRow();
        const group = row ? row.closest("details.grp[id], .lgroup") : lastFolded && document.getElementById(lastFolded);
        if (!group || !group.matches("details.grp[id], .lgroup") || (!row && isOpen(group))) {
          say("Select a row first; z folds its group");
          break;
        }
        const open = !isOpen(group);
        // Folding a group of PRs from one of them keeps its row selected.
        if (!open && group.matches(".lgroup")) selected[focus] = idOf(headerOf(group));
        setOpen(group, open);
        recordGroup(group, open);
        if (!open) lastFolded = group.id;
        draw(true);
        break;
      }
      case "e": {
        const row = page === "pr" && currentRow();
        if (!row || !editDraft(row)) return;
        break;
      }
      case "y":
      case "n":
      case "u": {
        if (page === "index" && e.key === "n") {
          filterToNeeds();
          break;
        }
        // Accept, reject or undo the selected draft, as its buttons do.
        const row = page === "pr" && currentRow();
        const status = { y: "accepted", n: "rejected", u: "pending" }[e.key];
        const button = row && row.querySelector('button[name="status"][value="' + status + '"]');
        if (!button) return;
        button.click();
        // Decided, it's done with; one that wasn't sent, as for a draft whose
        // text you're to choose first, keeps the selection.
        if (e.key !== "u" && deciding(row.id)) toNextUndecided();
        break;
      }
      case "Y": {
        // Accepts every pending draft, as the bar's button does.
        if (page !== "pr") return;
        const all = document.getElementById("accept-all");
        if (!all || all.matches(".gone")) {
          say("Y accepts every pending draft, when there are some");
          return;
        }
        all.click();
        break;
      }
      case "a": {
        // Opens the selected draft's Ask the agent to revise box, ready for your note.
        const row = page === "pr" && currentRow();
        const revise = row && row.querySelector("details.revise");
        if (!revise) {
          if (page === "pr") say("a revises the selected draft with the agent, when its run has a session");
          return;
        }
        revise.open = true;
        revise.querySelector("textarea").focus();
        break;
      }
      case "p": {
        // Previews what's accepted, leaving the rest undecided.
        if (!reviewBar()) return;
        startPreview(false);
        break;
      }
      case "r": {
        const target = subject();
        const href = target && target.dataset.reviewNow;
        if (href) openDialog(href, true);
        else say(RERUN_HINT);
        break;
      }
      case "x": {
        const target = subject();
        const form = target && target.querySelector("form.archive");
        if (form) form.requestSubmit();
        else say("x archives the selected PR");
        break;
      }
      case "Q":
        go("/queue");
        break;
      case "K":
      case "J": {
        // Move the selected queued run itself, rather than the cursor.
        const row = page === "queue" && currentRow();
        if (!row) return;
        const dir = e.key === "K" ? "up" : "down";
        const form = row.querySelector('form.qmove[data-dir="' + dir + '"]');
        const button = form && form.querySelector("button");
        if (!button || button.disabled) {
          // Disabled at the ends too, so say which it is.
          if (!row.hasAttribute("data-movable")) {
            say(
              row.classList.contains("running")
                ? "a running review can't be moved"
                : "a regeneration isn't in the queue"
            );
          } else {
            say(dir === "up" ? "already first in the queue" : "already last in the queue");
          }
          return;
        }
        form.requestSubmit();
        break;
      }
      case "R": {
        // Review all left, on a group's page or its row; the card always
        // asks, and leaves out a PR whose changes reach `.claude`.
        const row = groupRow();
        if (!row || page === "groups") return;
        if (!row.dataset.reviewLeft) {
          say("R reviews all the PRs left in the group, when there are some");
          break;
        }
        openDialog(row.dataset.reviewLeft, false, row);
        break;
      }
      case "C": {
        // Copy for Slack, on a group's page or its row, or the ungrouped
        // PRs' row; on the index, it takes the ticked rows from anywhere. A
        // group with no PRs, in the table of groups, has nothing to copy.
        const at = page === "label" ? groupRow() : (page === "index" || page === "groups") && currentRow();
        const row = at && at.matches("[data-copy], #lb-acts") ? at : null;
        if (!chosen(row).length) return;
        copyForSlack(row);
        break;
      }
      case "T":
        // Untick all.
        if (page !== "index") return;
        if (!ticks.size) say("T unticks the groups t ticked");
        else untick();
        break;
      case "S":
        if (page !== "queue") return;
        openDialog("/queue/clear-stale", true);
        break;
      case "X": {
        // On a row of a group of your PRs, Clear merged & closed; elsewhere
        // it shows or hides archived PRs.
        const row = groupRow();
        if (row && "mine" in row.dataset) {
          const clear = row.querySelector(".gclear");
          if (clear) clear.form.requestSubmit();
          else say("X clears the group's merged and closed PRs, when it has some");
          break;
        }
        const panes = document.getElementById("panes");
        if (!panes) return;
        go(panes.dataset.archivedHref);
        break;
      }
      case "b": {
        // Paste a batch, from the top bar's button; on a group's row, into
        // that group.
        if (!document.getElementById("paste-batch")) return;
        const row = groupRow();
        openDialog((row && row.dataset.paste) || "/intake", true, row);
        break;
      }
      case "/": {
        // The top bar's Review any PR box; the preventDefault below keeps
        // the slash out of it, and Firefox's quick find shut.
        const box = document.getElementById("review-any-pr");
        if (!box) return;
        box.focus();
        box.select();
        break;
      }
      case "c": {
        if (page === "queue") {
          const row = currentRow();
          if (!row) return;
          openDialog(row.dataset.cancel, true);
          break;
        }
        const target = subject();
        const href = target && target.dataset.chat;
        // On a PR page it names the card there, "#chat".
        const here = href && href.charAt(0) === "#" && document.querySelector(href);
        if (here) {
          // Scroll to the card and ready its Copy.
          here.scrollIntoView({ block: "nearest" });
          const copy = here.querySelector("button[data-copy]");
          if (copy) copy.focus();
        } else if (href) go(href);
        else say("c chats with the agent that reviewed the selected PR");
        break;
      }
      case "v":
      case "d": {
        // The selected row's reviewers, then with v again what its failing
        // optional checks mean, or its lead's run and drafts: focus opens the
        // popover, and Esc closes it.
        const listed = page === "index" || page === "label" || (page === "groups" && e.key === "d");
        const row = listed && currentRow();
        // In this order, not the row's, which has the checks' first.
        const kinds = e.key === "v" ? [".rb", ".ciopt"] : [".pp, .lbb"];
        const openers = row ? kinds.flatMap((kind) => Array.from(row.querySelectorAll(kind))) : [];
        const at = e.key === "v" ? openers.indexOf(document.activeElement) + 1 : 0;
        const opener = openers[at % openers.length];
        if (opener) opener.focus();
        else if (page === "groups" && listed) say("d shows the counts of an open group with PRs");
        else if (listed) say(e.key + " shows the selected row's " + (e.key === "v" ? "reviewers" : "run and drafts"));
        else return;
        break;
      }
      case "+": {
        // The selected row's "group" menu, its box focused.
        if (page !== "index") return;
        const row = currentRow();
        const menu = row && row.querySelector(GROUP_MENU);
        if (menu) openGroupMenu(menu);
        else say("+ adds the selected row's PR to a group");
        break;
      }
      case "f": {
        // On the index, the filter's text box.
        if (page === "index") {
          const box = document.getElementById("fq");
          if (!box) return;
          box.focus();
          box.select();
          break;
        }
        // The PR page's other view of its drafts.
        const other = page === "pr" && document.querySelector("#views a[data-view]:not(.cur)");
        if (!other) return;
        other.click();
        break;
      }
      case "t": {
        // On the index, ticks the selected group for Copy for Slack.
        if (page === "index") {
          const row = currentRow();
          const box = row && row.matches("[data-copy]") && row.querySelector(".gtick");
          if (box) setTick(row, !box.checked);
          else say("t ticks the selected group, to copy it with others");
          break;
        }
        // The PR's own review threads, below the drafts.
        const section = page === "pr" && document.getElementById("threads");
        if (!section) {
          if (page === "pr") say("t jumps to the PR's review threads, when it has some");
          return;
        }
        section.scrollIntoView({ block: "start" });
        break;
      }
      case "s": {
        // The files view's other layout.
        const other = page === "pr" && document.querySelector("#layouts a[data-layout]:not(.cur)");
        if (!other) return;
        other.click();
        break;
      }
      case "i": {
        const target = subject();
        const href = target && target.dataset.ignore;
        if (href) go(href);
        else say("i skips reviews you owe by title");
        break;
      }
      default:
        return;
    }
    e.preventDefault();
  }

  // A draft's body turns into its box, which saves as you leave it. The box
  // starts as tall as the text it replaces, and grows to fit what you type.
  // `unfocused` leaves the keys with the page.
  function editDraft(card, unfocused) {
    const box = card.querySelector(".edit textarea");
    if (!box) return false;
    // An accepted draft collapsed to one line opens before it's edited.
    card.classList.add("expanded");
    const body = card.querySelector(".body");
    box.dataset.minHeight = body ? body.offsetHeight : 0;
    card.classList.add("editing");
    fit(box);
    if (!unfocused) box.focus();
    return true;
  }

  // Presses the button of the confirm card in `root`, unless it waits.
  function confirmIn(root) {
    const form = root.querySelector("#confirm");
    const button = form && form.querySelector("button[type=submit], button:not([type])");
    if (form && !(button && button.disabled)) form.requestSubmit();
  }

  // Ctrl/Cmd-Enter in a box: a draft's is saved and accepted, a line is taken
  // as by Enter, and any other sends its form. Never a review: its form has
  // no box, and isn't sent from one.
  function sendBox(box) {
    shown = Date.now();
    if (box.matches(".dc .edit textarea")) {
      saveAndAccept(box);
      return;
    }
    const form = box.form;
    if (box.tagName === "INPUT") {
      const enter = new KeyboardEvent("keydown", { key: "Enter", bubbles: true, cancelable: true });
      if (!box.dispatchEvent(enter)) return;
    } else if (box.tagName !== "TEXTAREA") return;
    if (!form || form.closest("#submitpreview")) return;
    const button = Array.from(form.elements).find((b) => b.type === "submit");
    if (!button) form.requestSubmit();
    else if (!button.disabled) form.requestSubmit(button);
  }
  // Leaving the box saves it, as ever, and the Accept waits its turn behind
  // that: `editFailed` drops it if the text isn't saved.
  function saveAndAccept(box) {
    const card = box.closest(".dc");
    if (card.matches(".clash")) {
      say("First choose which text this draft keeps");
      return;
    }
    selected[focus] = card.id;
    box.blur();
    const button =
      card.querySelector('.decide button[value="accepted"]') ||
      (card.matches(".rejected") && card.querySelector(".decide button.undo"));
    if (button) {
      // A rejected draft has only Undo, whose form takes any decision.
      const was = button.value;
      button.value = "accepted";
      button.click();
      button.value = was;
    }
    draw(false);
    if (!button || deciding(card.id)) toNextUndecided();
  }

  // Sizes a text box to its content, however long, so it never scrolls,
  // but never shorter than it first was: for a draft's box, the text it
  // replaced.
  function fit(box) {
    if (box.dataset.minHeight === undefined) box.dataset.minHeight = box.offsetHeight;
    // Collapsing it to measure can shorten the page, which would scroll it.
    const scroll = window.scrollY;
    box.style.height = "0";
    const border = box.offsetHeight - box.clientHeight;
    box.style.height = Math.max(box.scrollHeight + border, Number(box.dataset.minHeight)) + "px";
    if (window.scrollY !== scroll) window.scrollTo(window.scrollX, scroll);
  }
  document.addEventListener("input", function (e) {
    if (e.target.matches(".dc textarea, .cf textarea")) fit(e.target);
  });

  document.addEventListener("click", function (e) {
    const body = e.target.closest(".dc .body[data-edit]");
    // Links, folds and images in its Markdown are for reading it.
    if (body && !e.target.closest(".md a, .md summary, .md .md-img, .md img")) editDraft(body.closest(".dc"));
    // The footer's Edit button, as the e key.
    const edit = e.target.closest("[data-edit-draft]");
    if (edit) editDraft(edit.closest(".dc"));
    // An accepted draft's one line, in the files view, opens to the card.
    const expand = e.target.closest("[data-expand-draft]");
    if (expand) expand.closest(".dc").classList.add("expanded");
  });

  document.addEventListener(
    "change",
    function (e) {
      if (e.target.dataset) delete e.target.dataset.putBack;
      // Nothing saves over a draft changed elsewhere until you've chosen.
      if (e.target.matches(".dc.clash .edit textarea")) e.stopPropagation();
    },
    true
  );

  // Your text for a draft that was changed elsewhere meanwhile: you say
  // which of the two it keeps.
  document.addEventListener("click", function (e) {
    const choice = e.target.closest("[data-clash]");
    if (!choice) return;
    const card = choice.closest(".dc");
    const form = choice.form;
    const box = form.elements.body;
    form.elements.was.value = form.dataset.now;
    card.classList.remove("clash");
    if (choice.dataset.clash === "mine") {
      box.dispatchEvent(new Event("change", { bubbles: true }));
    } else {
      box.value = box.defaultValue;
      delete box.dataset.putBack;
    }
    card.classList.remove("editing");
  });
  document.body.addEventListener("htmx:beforeRequest", function (e) {
    const form = e.detail.elt;
    // Accept all, and whatever else redraws the page, would drop your text.
    const page = e.detail.target.matches("main") && e.detail.target.querySelector(".dc.clash");
    if (page) page.scrollIntoView({ block: "nearest" });
    else if (!e.detail.target.matches(".dc.clash")) return;
    e.preventDefault();
    if (form.matches("form.choose")) form.reset();
    say(page ? "First choose which text the draft changed elsewhere keeps" : "First choose which text this draft keeps");
  });
  // An edit the server refused since the draft had changed: it answers with
  // the draft as it is. Put in at once, so that an Accept clicked to leave
  // the box, which waits on the edit, isn't sent for text you haven't seen.
  document.body.addEventListener("htmx:beforeSwap", function (e) {
    if (e.detail.xhr.status !== 412) return;
    e.detail.isError = false;
    const fresh = new DOMParser().parseFromString(e.detail.serverResponse, "text/html").querySelector(".dc");
    if (!bringUp(e.detail.target, fresh)) say(COPY_FIRST, true);
  });

  // Picking a comment to 👍 picks the 👍, before the form is sent on the
  // change, so it doesn't send whichever way was picked before.
  document.addEventListener(
    "change",
    function (e) {
      if (!e.target.matches(".dc form.choose select")) return;
      const react = e.target.form.querySelector('input[name="choice"][value="react"]');
      if (react) react.checked = true;
    },
    true
  );

  // An image in Markdown loads only when you ask: its placeholder has
  // where it's from, and becomes the image on a click, or Enter.
  function loadImage(placeholder) {
    const img = document.createElement("img");
    img.referrerPolicy = "no-referrer";
    img.alt = placeholder.dataset.alt || "";
    img.src = placeholder.dataset.src;
    placeholder.replaceWith(img);
  }
  document.addEventListener("click", function (e) {
    const placeholder = e.target.closest(".md .md-img[data-src]");
    if (!placeholder) return;
    // Not the link it may be in, this time.
    e.preventDefault();
    loadImage(placeholder);
  });
  document.addEventListener("keydown", function (e) {
    if (e.key !== "Enter" || !e.target.matches(".md .md-img[data-src]")) return;
    e.preventDefault();
    loadImage(e.target);
  });
  document.addEventListener("focusout", function (e) {
    const box = e.target.matches(".edit textarea") && e.target;
    if (!box || box.closest(".dc.clash")) return;
    // Text put back in a box counts as typed, though the browser, which
    // didn't see you type it, says nothing of a change.
    if (box.dataset.putBack) box.dispatchEvent(new Event("change", { bubbles: true }));
    whenReleased(function () {
      if (document.activeElement !== box) box.closest(".dc").classList.remove("editing");
    });
  });

  // What you'd typed and not saved when you last left this PR's page, by the
  // edit it was for, and the text each was typed over: for its next load,
  // which the server may answer before the save below reaches it.
  const LEFT_UNSAVED_KEY = "sanic-review.left-unsaved:" + window.location.pathname;
  function leftUnsaved() {
    try {
      return JSON.parse(window.sessionStorage.getItem(LEFT_UNSAVED_KEY) || "[]");
    } catch (err) {
      // Then the browser may still have put it back itself.
      return [];
    }
  }
  // Keeps `left` in place of what was kept. If it can't, only a save that
  // the server takes keeps the text.
  function keepUnsaved(left) {
    try {
      if (left.length > 0) window.sessionStorage.setItem(LEFT_UNSAVED_KEY, JSON.stringify(left));
      else window.sessionStorage.removeItem(LEFT_UNSAVED_KEY);
    } catch (err) {
      console.error("sanic: keeping unsaved text failed", err);
    }
  }
  // Puts it back in the boxes, for `draftsAgain` to settle: whether there
  // was any. A page the browser kept (`restored`) has it still. Text for
  // another run's drafts, which this page doesn't show, waits for theirs.
  function putLeftBack(restored) {
    const left = leftUnsaved();
    if (left.length === 0) return false;
    const forms = Array.from(document.querySelectorAll(".dc form.edit, .dc .revise form"));
    const formOf = (edit) => forms.find((form) => form.getAttribute("action") === edit.action);
    const here = left.filter(formOf);
    keepUnsaved(left.filter((edit) => !formOf(edit)));
    if (restored) return false;
    here.forEach(function (mine) {
      const form = formOf(mine);
      if (mine.note !== undefined) {
        form.elements.instruction.value = mine.note;
        return;
      }
      if (mine.body === form.elements.body.defaultValue) return;
      form.elements.body.value = mine.body;
      form.elements.was.value = mine.was;
    });
    return here.length > 0;
  }
  // Leaving the page from inside a box, by a shortcut or by closing the tab,
  // leaves the box without the browser saying so: save its text then too, and
  // any whose save the page's going may have cut short. Nothing waits on the
  // answer. One waiting for you to choose is only kept, as you haven't, and so
  // is a note to the agent you haven't sent.
  window.addEventListener("pagehide", function () {
    const unsaved = Array.from(document.querySelectorAll(".dc form.edit")).filter(function (form) {
      return form.elements.body.value !== form.elements.body.defaultValue;
    });
    const notes = Array.from(document.querySelectorAll(".dc .revise form")).filter(function (form) {
      return form.elements.instruction.value !== "" && !form.dataset.landed;
    });
    if (unsaved.length === 0 && notes.length === 0) return;
    const left = unsaved.map(function (form) {
      return { action: form.getAttribute("action"), was: form.elements.was.value, body: form.elements.body.value };
    });
    const unsent = notes.map(function (form) {
      return { action: form.getAttribute("action"), note: form.elements.instruction.value };
    });
    keepUnsaved(leftUnsaved().concat(left, unsent));
    unsaved.forEach(function (form) {
      if (form.closest(".dc.clash")) return;
      fetch(form.action, {
        method: "POST",
        credentials: "same-origin",
        body: new URLSearchParams(new FormData(form)),
        keepalive: true,
      }).catch(function (err) {
        console.error("sanic: saving a draft on leaving failed", err);
      });
    });
  });

  // An address typed in the top bar's Review any PR box, and not sent, goes
  // with you to the tab's next page, which has the box too.
  const REVIEW_ANY_KEY = "sanic-review.review-any";
  const reviewAny = document.getElementById("review-any-pr");
  if (reviewAny) {
    try {
      reviewAny.value = window.sessionStorage.getItem(REVIEW_ANY_KEY) || reviewAny.value;
    } catch (err) {
      // Without storage, the box starts empty.
    }
    window.addEventListener("pagehide", function () {
      try {
        window.sessionStorage.setItem(REVIEW_ANY_KEY, reviewAny.form.dataset.landed ? "" : reviewAny.value);
      } catch (err) {
        console.error("sanic: keeping the PR to review failed", err);
      }
    });
    // A page Back brings back whole has the box as you left it, though you may
    // have sent or emptied it on a later page.
    window.addEventListener("pageshow", function (e) {
      if (!e.persisted) return;
      try {
        const kept = window.sessionStorage.getItem(REVIEW_ANY_KEY);
        if (kept !== null) reviewAny.value = kept;
      } catch (err) {
        // Without storage, it stays as it was.
      }
    });
  }

  // A click goes where the pointer went down and came up; if the drafts
  // move in between, as when the box you leave folds or its save swaps in,
  // it lands on neither. So while a pointer is down those wait, until just
  // after its click, as do a run log's downloads, which change every moment.
  // Leaving by keyboard folds at once.
  let pressed = false;
  let held = [];
  // Saved drafts, or downloads, waiting to swap in, by what they replace.
  const heldSwaps = new Map();
  function whenReleased(f) {
    if (pressed) held.push(f);
    else f();
  }
  function release() {
    if (!pressed) return;
    pressed = false;
    // After the click, which comes right after the pointer's up.
    setTimeout(function () {
      const run = held;
      held = [];
      run.forEach(function (f) {
        f();
      });
      heldSwaps.forEach(function (swap) {
        swap();
      });
      heldSwaps.clear();
    });
  }
  document.addEventListener(
    "pointerdown",
    function () {
      pressed = true;
    },
    true
  );
  document.addEventListener("pointerup", release, true);
  document.addEventListener("pointercancel", release, true);
  window.addEventListener("blur", release);
  // An answer that redraws a draft, or all of `main`, keeps what's typed
  // there: Accept, Accept all and a saved edit bring none of it. One with no
  // box for some of it isn't swapped in.
  const carried = new WeakMap();
  document.body.addEventListener("htmx:beforeSwap", function (e) {
    const target = e.detail.target;
    if (!target.matches(".dc, .dls, main") || !e.detail.shouldSwap) return;
    const sent = e.detail.requestConfig;
    if (target.matches(".dc") && isEdit(sent.path)) editSaved(target, sent.parameters.body);
    const content = e.detail.serverResponse;
    if (pressed && !target.matches("main")) {
      e.detail.shouldSwap = false;
      heldSwaps.set(target, function () {
        if (target.isConnected) swapKeeping(target, content);
      });
      return;
    }
    if (target.matches(".dls")) return;
    const kept = carryTyped(target, content);
    if (!kept) {
      e.detail.shouldSwap = false;
      return;
    }
    if (kept.length > 0) carried.set(e.detail.xhr, kept);
    // Settled at once: later, htmx would undo what opened the card since, and
    // drop keys typed meanwhile.
    e.detail.swapOverride = "outerHTML settle:0";
  });
  document.body.addEventListener("htmx:afterSettle", function (e) {
    const kept = e.detail.xhr && e.target.matches(".dc, main") && carried.get(e.detail.xhr);
    if (!kept) return;
    carried.delete(e.detail.xhr);
    putTyped(kept, e.target, true);
  });
  // Puts `content` in place of `target`, as an answer to a request would.
  function swapWhole(target, content) {
    htmx.swap(target, content, { swapStyle: "outerHTML" }, { eventInfo: { target: target } });
  }
  // As swapWhole, keeping what's typed in `target`.
  function swapKeeping(target, content) {
    const kept = carryTyped(target, content);
    if (!kept) return;
    const id = target.id;
    swapWhole(target, content);
    putTyped(kept, document.getElementById(id), true);
  }
  // A newer request for the card answers with it as it is then, so a
  // save still waiting would only swap in something older.
  document.body.addEventListener("htmx:beforeRequest", function (e) {
    heldSwaps.delete(e.detail.target);
  });

  // What you ask of the drafts goes to the server one thing at a time, in the
  // order you asked, Accept all and its Undo included, so your last word on a
  // draft is the one that counts: the click that leaves a box both saves it
  // and, on Accept, decides on the draft. htmx queues a card's second itself,
  // but drops it, saying nothing, once the first's answer has replaced the
  // card with the form in it. So what waits is kept here, as it was when you
  // asked, and is sent from the page as it is by then. `id` is the card's, or
  // null for Accept all and its Undo.
  let asking = null;
  let waiting = [];
  // How many have been sent.
  let asks = 0;
  const isEdit = (path) => path.endsWith("/edit");
  const asksMain = (detail) => detail.target.matches("main") && detail.verb === "post";
  document.body.addEventListener("htmx:confirm", function (e) {
    const form = e.detail.elt;
    if (!form.matches("form")) return;
    const card = form.closest(".dc");
    if (!card && !asksMain(e.detail)) return;
    const by = e.detail.triggeringEvent;
    const data = new FormData(form, by && by.submitter);
    // Text that isn't saved, as when its save failed, is sent before
    // anything is decided over it.
    if (!isEdit(e.detail.path)) (card ? [card] : e.detail.target.querySelectorAll(".dc")).forEach(saveFirst);
    if (!asking) return;
    e.preventDefault();
    // A double click on Accept all would accept nothing the second time, and
    // its answer would replace the first's Undo.
    const last = waiting.at(-1) || asking;
    if (!card && !last.id && last.path === e.detail.path) return;
    waiting.push({ id: card && card.id, form: form, path: e.detail.path, data: data });
  });
  function saveFirst(card) {
    const box = card.querySelector(".edit textarea");
    if (!box || card.matches(".clash") || !unsaved(box)) return;
    const last = [asking].concat(waiting).findLast((ask) => ask && ask.id === card.id && isEdit(ask.path));
    if (!last || last.data.get("body") !== box.value) box.dispatchEvent(new Event("change", { bubbles: true }));
  }
  document.body.addEventListener("htmx:beforeRequest", function (e) {
    const target = e.detail.target;
    const sent = e.detail.requestConfig;
    if (e.defaultPrevented || sent.verb !== "post" || !target.matches("main, .dc")) return;
    const xhr = e.detail.xhr;
    const ask = { id: target.id || null, path: sent.path, data: sent.formData };
    asking = ask;
    asks += 1;
    // Unlike htmx's own events, this comes after the swap, and however the
    // request ends.
    xhr.addEventListener("loadend", function () {
      asking = null;
      if (isEdit(ask.path)) {
        if (xhr.status >= 200 && xhr.status < 300) editSaved(target, ask.data.get("body"));
        else editFailed(ask.id, xhr.status);
      } else if (xhr.status === 0) {
        say("The server didn't answer, so that may not have been done: reload the page to see", true);
      }
      sendWaiting();
    });
  });
  function sendWaiting() {
    // One that isn't sent, as for a draft whose text you're to choose first,
    // has said so, and the next has its turn.
    while (!asking && waiting.length > 0) {
      const next = waiting.shift();
      const target = next.id ? document.getElementById(next.id) : document.querySelector("main");
      if (!target) {
        say("That draft isn't on the page any more, so what you asked of it wasn't done", true);
        continue;
      }
      const edit = isEdit(next.path) && target.querySelector("form.edit");
      // The card it was typed in may be gone, so the text goes in this one's
      // box, to be there still if it isn't saved.
      if (edit && !unsaved(edit.elements.body)) {
        const last = waiting.findLast((ask) => ask.id === next.id && isEdit(ask.path)) || next;
        edit.elements.body.value = last.data.get("body");
        edit.elements.was.value = next.data.get("was");
      }
      const how = { source: target, target: target, swap: "outerHTML", values: next.data };
      if (!next.id) how.select = "main";
      htmx.ajax("POST", next.path, how);
    }
    if (asking) return;
    const run = afterAnswers;
    afterAnswers = [];
    run.forEach((f) => f());
  }
  // Runs `f` once the server has answered all you asked of the drafts.
  let afterAnswers = [];
  function whenAnswered(f) {
    if (asking || waiting.length > 0) afterAnswers.push(f);
    else f();
  }
  // Leaving the page sends what still waits, as nothing will once it's gone:
  // each draft's last decision, unless an edit of it isn't saved yet. These
  // go together, so none does while Accept all or its Undo is to come
  // before or after them.
  window.addEventListener("pagehide", function () {
    const asks = (asking ? [asking] : []).concat(waiting);
    const last = new Map(waiting.map((ask) => [ask.id, ask]));
    waiting = [];
    if (asks.some((ask) => !ask.id)) return;
    last.forEach(function (ask, id) {
      const card = document.getElementById(id);
      if (!card || card.matches(".clash") || asks.some((other) => other.id === id && isEdit(other.path))) return;
      fetch(ask.path, {
        method: "POST",
        credentials: "same-origin",
        body: new URLSearchParams(ask.data),
        keepalive: true,
      }).catch(function (err) {
        console.error("sanic: sending a decision on leaving failed", err);
      });
    });
  });
  // Until the saved card swaps in, the old one's box holds nothing unsaved;
  // and a later edit waiting to be sent was made over this text.
  function editSaved(card, body) {
    const form = card.querySelector("form.edit");
    if (form) {
      form.elements.was.value = body;
      form.elements.body.defaultValue = body;
    }
    waiting.forEach(function (ask) {
      if (ask.id === card.id && isEdit(ask.path)) ask.data.set("was", body);
    });
  }
  // Nothing is decided over text that wasn't saved, on that draft or on all
  // of them, and the text stays in sight.
  function editFailed(id, status) {
    const dropped = waiting.filter((ask) => !ask.id || ask.id === id);
    waiting = waiting.filter((ask) => !dropped.includes(ask));
    dropped.forEach(function (ask) {
      if (ask.form.matches("form.choose")) ask.form.reset();
    });
    const card = document.getElementById(id);
    const all = dropped.find((ask) => !ask.id);
    const undone = all
      ? ", so " + (all.path.endsWith("/undo") ? "the Undo of Accept all" : "Accept all") + " wasn't done"
      : dropped.some((ask) => !isEdit(ask.path))
        ? ", so nothing else you asked of this draft was done"
        : "";
    if (status === 412) {
      // Without the choice, `COPY_FIRST` has been said.
      if (undone && card && card.matches(".clash")) {
        say("The draft was changed elsewhere" + undone + ". First choose which text it keeps", true);
      }
      return;
    }
    say("Your edit wasn't saved (" + (status ? "status " + status : "the server didn't answer") + ")" + undone, true);
    const box = card && card.querySelector(".edit textarea");
    // After the fold that leaving the box may still be waiting to do.
    whenReleased(function () {
      if (!box || !box.isConnected) return;
      card.classList.add("expanded", "editing");
      // Leaving the box again tries again, though you type no more in it.
      box.dataset.putBack = "true";
      fit(box);
    });
  }

  // Run times in your own time zone: "today 10:42", else the date.
  function localTimes(root) {
    const now = new Date();
    const dayOf = function (d) {
      return d.toDateString();
    };
    const yesterday = new Date(now.getTime() - 86400000);
    root.querySelectorAll("time[datetime]:not(.ago)").forEach(function (t) {
      const at = new Date(t.dateTime);
      if (isNaN(at.getTime())) return;
      const clock = at.toLocaleTimeString([], { hour: "2-digit", minute: "2-digit" });
      const day =
        dayOf(at) === dayOf(now)
          ? "today"
          : dayOf(at) === dayOf(yesterday)
            ? "yesterday"
            : at.toLocaleDateString();
      t.title = at.toString();
      t.textContent = day + " " + clock;
    });
  }
  localTimes(document);
  // The lists' reread swaps the top bar's counts in out of band, the
  // sync status's time with them.
  document.body.addEventListener("htmx:oobAfterSwap", function (e) {
    if (e.detail.target && e.detail.target.isConnected) localTimes(e.detail.target);
  });

  // The table of groups, scrolled sideways in a narrow window, comes back
  // from a refresh where it was. Before the handlers that place popovers.
  if (page === "groups") {
    let scrolled = 0;
    const wrap = () => document.querySelector(".gtable-wrap");
    document.body.addEventListener("htmx:beforeSwap", function () {
      scrolled = wrap() ? wrap().scrollLeft : 0;
    });
    document.body.addEventListener("htmx:afterSwap", function () {
      if (wrap()) wrap().scrollLeft = scrolled;
    });
  }

  // The index's popovers: who reviewed a PR (.rb), what's behind its
  // lead (.pp), a group's counts, from its bar (.lbb), and what failing
  // optional checks mean (.ciopt), here and in a PR page's header. CSS shows
  // them on hover and focus; while one is shown it's pinned to the window beside
  // its opener, so a row can't clip it.
  const OPENERS = ".rb, .pp, .lbb, .ciopt";
  const HOVERED = ".rb:hover, .pp:hover, .lbb:hover, .ciopt:hover";
  function popover(el) {
    return el && el.matches && el.matches(OPENERS) ? el : null;
  }
  function place(opener) {
    const pop = opener.querySelector(".pop");
    if (!pop) return;
    pop.classList.add("fixed");
    const r = opener.getBoundingClientRect();
    const w = pop.offsetWidth;
    const h = pop.offsetHeight;
    const left = Math.max(8, Math.min(r.left, window.innerWidth - w - 8));
    let top = r.bottom + 4;
    if (top + h > window.innerHeight - 8) top = Math.max(8, r.top - h - 4);
    pop.style.left = left + "px";
    pop.style.top = top + "px";
  }
  function unplace(opener) {
    const pop = opener.querySelector(".pop");
    if (!pop) return;
    pop.classList.remove("fixed");
    pop.style.left = "";
    pop.style.top = "";
    // An empty `style` left behind would be one more inline style for
    // anything that copies attributes to trip the CSP on.
    if (!pop.getAttribute("style")) pop.removeAttribute("style");
  }
  document.addEventListener("mouseover", function (e) {
    const opener = e.target.closest && e.target.closest(OPENERS);
    if (opener && !opener.contains(e.relatedTarget)) place(opener);
  });
  document.addEventListener("mouseout", function (e) {
    const opener = e.target.closest && e.target.closest(OPENERS);
    if (opener && !opener.contains(e.relatedTarget) && document.activeElement !== opener) {
      unplace(opener);
    }
  });
  document.addEventListener("focusin", function (e) {
    if (popover(e.target)) place(e.target);
  });
  document.addEventListener("focusout", function (e) {
    if (popover(e.target) && !e.target.matches(":hover")) unplace(e.target);
  });
  window.addEventListener(
    "scroll",
    function () {
      const active = popover(document.activeElement);
      if (active) place(active);
      document.querySelectorAll(HOVERED).forEach(place);
    },
    { passive: true }
  );

  // A row or popover opener the mouse rests on as a refresh swaps it out
  // comes back marked `.hov`, which the stylesheet treats as hover: the
  // browser calls the new one hovered only at its next hover update, a
  // paint later, so without the mark the row's hover look and the
  // popover blink out on every refresh. The marks go at the mouse's next
  // event, by when :hover has caught up.
  const HOVERABLE = ".ib:hover, .ib > .t a:hover, .aip:hover, .gtable [data-row]:hover, " + HOVERED;
  let hovMarks = [];
  function markOf(el) {
    if (popover(el)) {
      const id = el.getAttribute("aria-describedby");
      return id ? '[aria-describedby="' + CSS.escape(id) + '"]' : null;
    }
    // A row's title link, by its row.
    const row = el.matches("a") ? el.closest(".ib") : el;
    const at = row.dataset.key
      ? '[data-row][data-key="' + CSS.escape(row.dataset.key) + '"]'
      : row.id
        ? "#" + CSS.escape(row.id)
        : null;
    return at && row !== el ? at + " > .t a" : at;
  }
  // Before a swap; a later swap of the same refresh, with the hovered
  // ones already gone, keeps what the first found.
  function noteHovered() {
    const found = Array.from(document.querySelectorAll(HOVERABLE)).map(markOf).filter(Boolean);
    if (found.length) hovMarks = found;
  }
  function applyHovered() {
    hovMarks.forEach(function (mark) {
      document.querySelectorAll(mark).forEach(function (el) {
        el.classList.add("hov");
        if (popover(el)) place(el);
      });
    });
  }
  function clearHovered() {
    if (!hovMarks.length) return;
    hovMarks = [];
    document.querySelectorAll(".hov").forEach(function (el) {
      el.classList.remove("hov");
      if (popover(el) && !el.matches(":hover") && document.activeElement !== el) unplace(el);
    });
  }
  ["mousemove", "mouseover", "mouseout"].forEach(function (type) {
    document.addEventListener(type, clearHovered, true);
  });

  document.addEventListener("keydown", onKey);
  // A link to a confirm page opens its card over this page instead; a
  // click with a modifier, or a middle click, still opens the page.
  document.addEventListener("click", function (e) {
    const link = e.target.closest("a[data-dialog]");
    if (!link || e.button !== 0 || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
    e.preventDefault();
    openDialog(link.href, Date.now() - shown >= SETTLE_MS, link);
  });
  if (dialog) {
    dialog.addEventListener("submit", sendFromDialog);
    dialog.addEventListener("click", function (e) {
      // Clicks settle as keys do: the second click of a double click on a
      // link that opened it mustn't land on its Confirm.
      if (Date.now() - shown < SETTLE_MS) {
        e.preventDefault();
        return;
      }
      // Cancel, or a click outside the card, closes it. A post's result card
      // has nothing to cancel, so its back link goes where it says.
      // The paste cards are not results: their Cancel closes the dialog.
      const result =
        dialog.dataset.result && !dialog.querySelector("#confirm, .cf[data-intake]");
      if (e.target === dialog || (!result && e.target.closest("#cancel"))) {
        e.preventDefault();
        closeDialog();
      }
    });
  }
  // Paste a batch. The label combobox is ported from pr-roundup's tag picker
  // (tools/pr-roundup/assets/app.js, MIT OR Apache-2.0, same author).
  const INTAKE = ".cf[data-intake]";
  // As paste.rs words them, which is what a card says before any box is ticked.
  const HELD_LINE = "will be held: manual reviews. Start them from the group page.";
  const NONE_LINE = "Nothing would be added.";
  const combo = { input: null, menu: null, items: [], index: -1, typed: false };

  // The paste or preview card the event is in or, for a key typed with
  // nothing focused, the one open.
  function intakeCard(target) {
    const inside = target && target.closest && target.closest(INTAKE);
    if (inside) return inside;
    if (dialogOpen()) return dialog.querySelector(INTAKE);
    return document.querySelector("main " + INTAKE);
  }

  function plural(n, one, many) {
    return n + " " + (n === 1 ? one : many);
  }

  function localDay() {
    const d = new Date();
    const pad = function (n) {
      return String(n).padStart(2, "0");
    };
    return d.getFullYear() + "-" + pad(d.getMonth() + 1) + "-" + pad(d.getDate());
  }

  function bytesOf(text) {
    return new TextEncoder().encode(text).length;
  }

  function pasteError(form, text) {
    let line = form.querySelector(".pb-err");
    if (!line) {
      line = document.createElement("p");
      line.className = "pb-err";
      line.setAttribute("role", "alert");
      form.querySelector(".pb-note").before(line);
    }
    line.textContent = text;
  }

  // Why the paste is too long to send, in the server's words, or "".
  function tooLong(form) {
    const max = Number(form.dataset.maxBytes);
    const bytes = bytesOf(form.elements.text.value) + bytesOf(form.elements.html.value);
    return max && bytes > max ? "the paste is " + bytes + " bytes; the limit is " + max : "";
  }

  // The live list beside the paste box: the PRs Preview would read, asked of
  // the server, which only parses for it. Each form's latest read is the
  // only one that may land, and only while its card is still on the page.
  const TYPING_MS = 250;
  const READ_LIMIT_MS = 10000;
  const pasteReads = new WeakMap();
  function readPaste(form, wait) {
    const panel = form.closest(INTAKE).querySelector(".pb-found");
    if (!panel) return;
    const last = pasteReads.get(form);
    if (last) {
      clearTimeout(last.timer);
      last.control.abort();
    }
    const read = { control: new AbortController(), timer: 0 };
    pasteReads.set(form, read);
    const current = function () {
      return pasteReads.get(form) === read && form.isConnected;
    };
    read.timer = setTimeout(function () {
      if (!current()) return;
      writeFields(form);
      const long = tooLong(form);
      if (long) {
        showFound(panel, long, []);
        return;
      }
      // No answer in time is a failure, so an old list doesn't stay.
      read.timer = setTimeout(function () {
        read.control.abort();
      }, READ_LIMIT_MS);
      fetch(panel.dataset.read, {
        method: "POST",
        credentials: "same-origin",
        body: new URLSearchParams(new FormData(form)),
        signal: read.control.signal,
      })
        .then(function (resp) {
          if (!resp.ok) throw new Error(String(resp.status));
          return resp.text();
        })
        .then(function (text) {
          if (!current()) return;
          const answer = new DOMParser().parseFromString(text, "text/html");
          showFound(
            panel,
            answer.querySelector(".pb-said").textContent,
            Array.from(answer.querySelectorAll(".pb-prs > li"), function (li) {
              return document.importNode(li, true);
            })
          );
        })
        .catch(function () {
          if (current()) showFound(panel, "Couldn't list the PRs here. Preview still reads the paste.", []);
        })
        .finally(function () {
          clearTimeout(read.timer);
        });
    }, wait);
  }

  // The line is changed in place, and only when it says something new, so a
  // screen reader hears each count once.
  function showFound(panel, text, items) {
    const said = panel.querySelector(".pb-said");
    if (said.textContent !== text) said.textContent = text;
    const list = panel.querySelector(".pb-prs");
    list.replaceChildren.apply(list, items);
  }

  // The paste box. The textarea becomes an editor where pasted links show as
  // links, and the form's `text` and `html` are written from what the editor
  // holds, so what you see is what is sent. Without the script the textarea
  // stays. A paste is untrusted: the browser never inserts it. It's parsed
  // into an inert document, and `cleaned` builds new nodes from that, with no
  // attribute but a link's checked href.
  const EDITOR = ".pb-edit";
  const HTML_NS = "http://www.w3.org/1999/xhtml";
  // Dropped with everything in them; any other unknown tag leaves its text.
  const DROPPED =
    /^(script|style|template|iframe|noframes|noembed|object|embed|applet|audio|video|canvas|head|title)$/;
  const BLOCK =
    /^(p|div|h[1-6]|blockquote|pre|table|caption|tr|section|article|header|footer|main|aside|nav|address|figure|figcaption|fieldset|form|dl|dt|dd|details|summary)$/;
  // A character that shows: not a space, a control or a zero-width one.
  const VISIBLE = /[^\s\p{Default_Ignorable_Code_Point}\p{Cc}\p{Cf}\u2800]/u;
  // What the server ends a word at, and what it trims from one.
  const WORD_ENDS = /[\s<>|()"'`,]+/;
  const WORD_TRIM = /[.:;!?]+$/;
  // Lists nested deeper are flattened into the last.
  const LISTS_MAX = 6;
  // Clipboard HTML longer than this isn't parsed. Most of it is markup that
  // is dropped, so it's far over what the form may send.
  const PARSE_MAX = 8 << 20;
  // Images are dropped, so one's data doesn't count toward that.
  const INLINE_IMAGE = /\bsrc="data:image\/[^"<>\s]*"/gi;
  const TAG = /<(\/?)([a-z][a-z0-9-]*)(?=[\s/>])[^<>]*>/gi;
  const VOID = /^(area|base|br|col|embed|hr|img|input|link|meta|param|source|track|wbr)$/i;
  // Tags whose content isn't parsed as tags, so it goes with them.
  const RAW = /^(script|style|iframe|noframes|noembed|title)$/;
  const NESTING_MAX = 200;
  const LONG_PASTE = 500;
  const HISTORY_MAX = 50;
  // The elements the history may hold in all, past its latest state.
  const HISTORY_NODES = 100000;
  const TYPING_RUN_MS = 1000;
  // Each editor's undo history, and the fields it last wrote.
  const edits = new WeakMap();

  // A form's own properties can be hidden by its inputs' names, so a pasted
  // node is read through the prototypes.
  function reader(proto, name) {
    const get = Object.getOwnPropertyDescriptor(proto, name).get;
    return (node) => get.call(node);
  }
  const typeOf = reader(Node.prototype, "nodeType");
  const childrenOf = reader(Node.prototype, "childNodes");
  const nameOf = reader(Element.prototype, "localName");
  const nsOf = reader(Element.prototype, "namespaceURI");
  const styleOf = reader(HTMLElement.prototype, "style");

  function httpsUrl(href) {
    try {
      const url = new URL(href);
      return url.protocol === "https:" ? url.href : "";
    } catch (err) {
      return "";
    }
  }

  // New nodes, in a fragment, for what `from` holds: text, breaks, lists,
  // bold, italic, https links, and a div for each line of a block. They nest
  // no deeper than the lists and one each of the rest, however deep `from`
  // does. `kept`: `from` is the editor or came from one, so its spaces and
  // newlines are as typed, and a link without visible text is only its text;
  // in a paste they collapse, and such a link shows its URL. Null if it would
  // hold more than `max` characters.
  function cleaned(from, kept, max) {
    const all = document.createDocumentFragment();
    // Where blocks and loose text go: `all`, or the list or item open in it.
    let box = all;
    // The line's div in a block, and the inline elements open at its end.
    let line = null;
    let open = [];
    // The text not yet in a node, and where it goes.
    let words = "";
    let place = null;
    let size = 0;
    // Whether the line has nothing in it yet, or ends in a space.
    let fresh = true;
    let spaced = false;
    // A space before anything else, kept only if text follows it.
    let first = !kept;
    let lead = false;

    function count(n) {
      size += n;
      return size <= max;
    }
    function flush() {
      if (words) place.append(words);
      words = "";
    }
    function endLine() {
      flush();
      line = null;
      place = null;
      open = [];
      fresh = true;
      spaced = false;
      first = false;
    }
    // The element for a leaf in context `c`, sharing what's open.
    function placeFor(c) {
      if (c.block && !line) {
        line = document.createElement("div");
        box.append(line);
        count(1);
      }
      const want = [];
      if (c.link) want.push([c.link, "a"]);
      if (c.b) want.push(["b", "b"]);
      if (c.i) want.push(["i", "i"]);
      let same = 0;
      while (same < open.length && same < want.length && open[same].key === want[same][0]) same += 1;
      if (same === open.length && same === want.length && place) return;
      flush();
      open.length = same;
      want.slice(same).forEach(function (w) {
        const el = document.createElement(w[1]);
        if (w[1] === "a") {
          el.setAttribute("href", c.link.href);
          count(c.link.href.length);
        }
        (open.length ? open[open.length - 1].el : line || box).append(el);
        open.push({ key: w[0], el: el });
      });
      place = open.length ? open[open.length - 1].el : line || box;
    }
    function putBreak(c) {
      placeFor(c);
      flush();
      place.append(document.createElement("br"));
      fresh = true;
      spaced = false;
      first = false;
      count(1);
    }
    function putText(text, c) {
      if (!kept && !c.pre) {
        text = text.replace(/\s+/g, " ");
        if ((spaced || (fresh && !first)) && text[0] === " ") text = text.slice(1);
        if (first && text === " ") {
          lead = true;
          return;
        }
        if (first && lead && text[0] !== " ") text = " " + text;
      }
      if (!text) return;
      placeFor(c);
      words += text;
      fresh = false;
      first = false;
      spaced = text.endsWith(" ");
      if (c.link && VISIBLE.test(text)) c.link.seen = true;
      count(text.length);
    }
    function putLines(text, c) {
      let at = 0;
      for (const end of text.matchAll(/\r\n?|\n/g)) {
        putText(text.slice(at, end.index), c);
        putBreak(c);
        at = end.index + end[0].length;
        if (size > max) return;
      }
      putText(text.slice(at), c);
    }
    // Walks `node` in a list or item of its own; one left empty goes again.
    function inside(name, node, c) {
      const was = box;
      endLine();
      box = document.createElement(name);
      was.append(box);
      count(1);
      walk(node, c);
      endLine();
      if (!box.hasChildNodes()) box.remove();
      box = was;
    }
    function walk(node, c) {
      for (const child of childrenOf(node)) {
        if (size > max) return;
        visit(child, c);
      }
    }
    function visit(node, c) {
      if (typeOf(node) === Node.TEXT_NODE) {
        if (kept || c.pre) putLines(node.data, c);
        else putText(node.data, c);
        return;
      }
      // SVG and MathML go whole, as they have links and scripts of their own.
      if (typeOf(node) !== Node.ELEMENT_NODE || nsOf(node) !== HTML_NS) return;
      const name = nameOf(node);
      if (DROPPED.test(name)) return;
      if (name === "br" || name === "hr") {
        putBreak(c);
        return;
      }
      const style = styleOf(node);
      const next = Object.assign({}, c);
      if (name === "pre" || /^(pre|break-spaces)/.test(style.whiteSpace)) next.pre = true;
      if (name === "b" || name === "strong") next.b = true;
      if (name === "i" || name === "em") next.i = true;
      if (name === "a") {
        const href = httpsUrl(node.getAttribute("href"));
        const shown = !kept || VISIBLE.test(node.textContent);
        next.link = href && shown ? { href: href, seen: false } : null;
      }
      if ((name === "ul" || name === "ol") && c.lists < LISTS_MAX) {
        next.lists += 1;
        next.list = true;
        next.block = false;
        inside(name, node, next);
      } else if (name === "li" && c.list) {
        next.list = false;
        next.block = false;
        inside("li", node, next);
      } else if (/^(ul|ol|li)$/.test(name) || BLOCK.test(name) || style.display === "block") {
        next.block = true;
        next.list = c.list && name !== "li";
        endLine();
        walk(node, next);
        endLine();
      } else {
        walk(node, next);
        // Else a cell's text runs into the next: `o/r#1` then `5` would
        // read as `o/r#15`.
        if (name === "td" || name === "th") putText(" ", c);
      }
      if (name === "a" && next.link && !next.link.seen) putText(next.link.href, next);
    }

    walk(from, { link: null, b: false, i: false, pre: false, block: false, list: false, lists: 0 });
    flush();
    return size > max ? null : all;
  }

  // `html` without the nesting, if its tags nest or stay open past any real
  // copy, since the browser's parser takes seconds over thousands of them.
  // Its links stay, blocks become breaks, and any other tag goes. Only how
  // it reads changes: what's left is parsed and cleaned like any other.
  function untangled(html) {
    let depth = 0;
    for (const tag of html.matchAll(TAG)) {
      if (!VOID.test(tag[2])) depth = Math.max(0, depth + (tag[1] ? -1 : 1));
      if (depth > NESTING_MAX) {
        return html
          .replace(TAG, function (whole, close, name) {
            name = name.toLowerCase();
            if (name === "a" || RAW.test(name)) return whole;
            if (/^(br|hr|ul|ol|li)$/.test(name) || BLOCK.test(name)) return "<br>";
            return name === "td" || name === "th" ? " " : "";
          })
          .replace(/<br>(?:\s*<br>)+/g, "<br>");
      }
    }
    return html;
  }

  // `html` parsed and cleaned: null if it's over `max`.
  function nodesOf(html, kept, max) {
    if (html.length > PARSE_MAX) html = html.replace(INLINE_IMAGE, "");
    if (html.length > PARSE_MAX) return null;
    html = untangled(html);
    return cleaned(new DOMParser().parseFromString(html, "text/html").body, kept, max);
  }

  // Text and the breaks for its newlines.
  function plainNodes(text) {
    const all = document.createDocumentFragment();
    text.split(/\r\n?|\n/).forEach(function (line, i) {
      if (i > 0) all.append(document.createElement("br"));
      if (line) all.append(line);
    });
    return all;
  }

  // The editor's lines as text, where a block or a break ends one.
  function textOf(editor) {
    let text = "";
    let fresh = true;
    const end = function () {
      text += "\n";
      fresh = true;
    };
    const walk = function (node) {
      if (node.nodeType === Node.TEXT_NODE) {
        if (node.data) {
          text += node.data.replace(/[\u00a0\t]/g, " ");
          fresh = node.data.endsWith("\n");
        }
        return;
      }
      if (node.localName === "br") {
        end();
        return;
      }
      const block = /^(div|p|ul|ol|li)$/.test(node.localName);
      if (block && !fresh) end();
      node.childNodes.forEach(walk);
      if (block && !fresh) end();
    };
    editor.childNodes.forEach(walk);
    // The last block's end is not a line of its own.
    return text.replace(/\n$/, "");
  }

  function isBlank(node) {
    return !VISIBLE.test(node.textContent);
  }

  // Writes the form's fields from its editor, if it changed since. The HTML
  // goes only when there is a link to keep, since the text says the rest.
  function writeFields(form) {
    const editor = form.querySelector(EDITOR);
    const edit = editor && edits.get(editor);
    if (!edit || !edit.changed) return;
    edit.changed = false;
    const blank = isBlank(editor);
    let html = "";
    if (!blank && editor.querySelector("a")) {
      const box = document.createElement("div");
      box.append(cleaned(editor, true, Infinity));
      if (box.querySelector("a")) html = box.innerHTML;
    }
    form.elements.text.value = blank ? "" : textOf(editor);
    form.elements.html.value = html;
    edit.text = form.elements.text.value;
    edit.html = html;
  }

  // Fills the editor from the form's fields, as the server refilled them
  // after a refused preview or the browser did on coming back.
  function fillEditor(editor) {
    const form = editor.closest("form");
    const edit = edits.get(editor);
    writeFields(form);
    const text = form.elements.text.value;
    const html = form.elements.html.value;
    if (edit.text === text && edit.html === html) return;
    editor.replaceChildren((html && nodesOf(html, true, Infinity)) || plainNodes(text));
    edit.past = [];
    edit.future = [];
    edit.changed = true;
    writeFields(form);
    showEmpty(editor);
  }

  // The placeholder shows while there's no text and at most a break.
  function showEmpty(editor) {
    const few = editor.getElementsByTagName("*").length < 2;
    editor.classList.toggle("empty", few && !editor.textContent);
  }

  function setupEditor(form) {
    if (form.querySelector(EDITOR)) return;
    const area = form.elements.text;
    const label = form.querySelector("label.instruction");
    const editor = document.createElement("div");
    editor.className = "pb-edit";
    editor.contentEditable = "true";
    editor.spellcheck = false;
    editor.setAttribute("role", "textbox");
    editor.setAttribute("aria-multiline", "true");
    editor.setAttribute("aria-labelledby", label.id);
    editor.setAttribute("aria-placeholder", area.placeholder);
    editor.dataset.placeholder = area.placeholder;
    // Where the dialog puts the focus as it opens.
    area.removeAttribute("autofocus");
    editor.setAttribute("autofocus", "");
    area.hidden = true;
    area.before(editor);
    label.addEventListener("click", function () {
      editor.focus();
    });
    edits.set(editor, {
      past: [],
      future: [],
      before: null,
      run: "",
      at: 0,
      changed: false,
      text: "",
      html: "",
      // The last line of the last paste, until the next edit.
      pasted: null,
    });
    fillEditor(editor);
    showEmpty(editor);
    editor.focus();
  }

  // Undo is the script's own: the browser's can't take back nodes a script
  // put in, and only an HTML string could go in through it. A state is a copy
  // of the editor's nodes and where the caret was, as child indexes.
  function snapshot(editor) {
    const sel = window.getSelection();
    let at = null;
    if (sel.focusNode && editor.contains(sel.focusNode)) {
      at = [sel.focusOffset];
      for (let n = sel.focusNode; n !== editor; n = n.parentNode) {
        at.unshift(Array.prototype.indexOf.call(n.parentNode.childNodes, n));
      }
    }
    const nodes = document.createDocumentFragment();
    editor.childNodes.forEach(function (n) {
      nodes.append(n.cloneNode(true));
    });
    const pasted = atPasteEnd(edits.get(editor).pasted, rangeIn(editor));
    return { nodes: nodes, at: at, size: editor.getElementsByTagName("*").length, pasted: pasted };
  }

  function restore(editor, state) {
    editor.replaceChildren(state.nodes);
    let node = editor;
    const at = state.at || [editor.childNodes.length];
    at.slice(0, -1).forEach(function (i) {
      node = node.childNodes[i];
    });
    window.getSelection().collapse(node, at[at.length - 1]);
    const el = node.nodeType === Node.ELEMENT_NODE ? node : node.parentNode;
    edits.get(editor).pasted = state.pasted ? el.closest(EDITOR + " :is(div, li)") : null;
  }

  function stepHistory(editor, back) {
    const edit = edits.get(editor);
    const from = back ? edit.past : edit.future;
    if (!from.length) return;
    (back ? edit.future : edit.past).push(snapshot(editor));
    edit.run = "";
    restore(editor, from.pop());
    changed(editor, TYPING_MS);
  }

  // Before a change to the editor: keeps its state if the change is a step
  // of its own, and not more of a run of typing. `run`: the kind of typing,
  // or "" for a change that always is one.
  function beforeEdit(editor, run) {
    const edit = edits.get(editor);
    const now = Date.now();
    const more = run && run === edit.run && now - edit.at <= TYPING_RUN_MS;
    // One kept for typing that changed nothing stays for the rest of its run.
    if (!more) edit.before = snapshot(editor);
    edit.run = run;
    edit.at = now;
  }

  // After it: the kept state joins the history, then the list is read.
  function edited(editor, wait) {
    const edit = edits.get(editor);
    if (edit.before) edit.past.push(edit.before);
    edit.before = null;
    edit.future = [];
    let held = edit.past.reduce((n, state) => n + state.size, 0);
    while (edit.past.length > 1 && (edit.past.length > HISTORY_MAX || held > HISTORY_NODES)) {
      held -= edit.past.shift().size;
    }
    changed(editor, wait);
  }

  // The fields are written when the list is read, which waits for a pause in
  // typing, or sooner if the form is sent or the page left.
  function changed(editor, wait) {
    const form = editor.closest("form");
    edits.get(editor).changed = true;
    showEmpty(editor);
    // What was wrong with the last paste may not be wrong with this one; the
    // list says.
    const error = form.querySelector(".pb-err");
    if (error) error.remove();
    readPaste(form, wait);
  }
  window.addEventListener("pagehide", function () {
    document.querySelectorAll("form.pb-paste").forEach(writeFields);
  });

  // Puts `nodes` in place of what `range` covers, the caret after them, and
  // then `tail`, if any.
  function insertNodes(editor, range, nodes, tail) {
    const edit = edits.get(editor);
    if (atPasteEnd(edit.pasted, range)) {
      // Its own line, at the top level, or posts pasted in a row would nest.
      let top = edit.pasted;
      while (top.parentNode !== editor) top = top.parentNode;
      range.setStartAfter(top);
      range.collapse(true);
    }
    if (!range.collapsed) {
      range.deleteContents();
      // What the deletion leaves of the elements it cut through.
      Array.from(editor.querySelectorAll("a, b, i, li, ul, ol, div"))
        .reverse()
        .forEach(function (el) {
          if (!el.textContent && !el.querySelector("br") && !el.contains(range.startContainer)) el.remove();
        });
      dropUnseenLinks(editor);
    }
    if (!editor.textContent) {
      editor.replaceChildren();
      range.selectNodeContents(editor);
    }
    // Inside a link, the link is split around them.
    const start = range.startContainer;
    const link = (start.nodeType === Node.ELEMENT_NODE ? start : start.parentNode).closest(EDITOR + " a");
    if (link) {
      range.setEndAfter(link);
      const tail = range.extractContents();
      link.after(tail);
      range.setStartAfter(link);
      range.collapse(true);
      [link, link.nextSibling].forEach(function (half) {
        if (half && !half.textContent) half.remove();
      });
    }
    const first = nodes.firstChild;
    const caret = document.createElement("span");
    nodes.append(caret);
    if (tail) nodes.append(tail);
    // In the dialog over the index, Chrome takes so long for each node put
    // in during a paste that a long one hangs. So the editor is out of the
    // page while they go in.
    if (nodes.childNodes.length > LONG_PASTE) {
      const at = [range.startContainer, range.startOffset];
      const area = editor.nextSibling;
      editor.remove();
      range = document.createRange();
      range.setStart(at[0], at[1]);
      range.insertNode(nodes);
      area.before(editor);
      editor.focus({ preventScroll: true });
    } else {
      range.insertNode(nodes);
    }
    dropUnseenLinks(editor);
    if (runsOn(editor, first)) first.before(document.createElement("br"));
    caret.scrollIntoView({ block: "nearest" });
    range.setStartBefore(caret);
    // In the last line put in, not after its block: what's typed there would
    // go to the start of the line below.
    edit.pasted = null;
    let line = caret.previousSibling;
    while (line && /^(div|ul|ol|li)$/.test(line.localName)) {
      range.setStart(line, line.childNodes.length);
      edit.pasted = line;
      line = line.lastChild;
    }
    range.collapse(true);
    caret.remove();
    const sel = window.getSelection();
    sel.removeAllRanges();
    sel.addRange(range);
  }

  // Whether `range` is a caret at the end of `line`, the last one pasted.
  function atPasteEnd(line, range) {
    if (!line || !line.isConnected || !range.collapsed || !line.contains(range.startContainer)) return false;
    const rest = range.cloneRange();
    rest.setEnd(line, line.childNodes.length);
    return !rest.toString();
  }

  // Whether what a paste put in, from `first`, joins what's before it on its
  // line so that a URL would be misread: the paste starts with one, or with a
  // link, and not after a space or an opening mark, or follows one directly.
  function runsOn(editor, first) {
    if (/^(br|div|ul|ol)$/.test(first.localName)) return false;
    const block = (node) => node.parentNode.closest("div, ul, ol, li");
    const back = document.createTreeWalker(editor);
    back.currentNode = first;
    let before = "";
    while (back.previousNode()) {
      const node = back.currentNode;
      if (node.nodeType !== Node.TEXT_NODE) {
        if (node.localName === "br" || node === block(first)) break;
      } else if (block(node) !== block(first)) {
        break;
      } else {
        before = node.data + before;
      }
    }
    let lead = first;
    while (lead.localName !== "a" && lead.firstChild) lead = lead.firstChild;
    const url = lead.localName === "a" || /^https:\/\//i.test(first.textContent);
    if (url && /[^\s([{<"'`\u201c\u2018\u00ab]$/.test(before)) return true;
    return /https:\/\/[^\s<>|()"'`,]*$/i.test(before) && !/^\s/.test(first.textContent);
  }

  // A link with no visible text would be sent unseen, so it's only what text
  // it has, with the caret where it was.
  function dropUnseenLinks(editor) {
    const sel = window.getSelection();
    editor.querySelectorAll("a").forEach(function (link) {
      if (!isBlank(link)) return;
      const node = sel.focusNode;
      const offset = sel.focusOffset;
      const inside = node && node !== link && link.contains(node);
      while (link.firstChild) link.before(link.firstChild);
      link.remove();
      if (inside) sel.collapse(node, offset);
    });
  }

  // The lines of a paste's `text` with a word that could name a PR and that
  // its HTML, in `nodes`, has neither as text nor as a link's URL. The server
  // says what is a PR; this only keeps what it could read from being lost.
  function linesMissing(text, nodes) {
    const words = (from) => from.split(WORD_ENDS).map((word) => word.replace(WORD_TRIM, ""));
    const box = document.createElement("div");
    box.append(nodes.cloneNode(true));
    box.querySelectorAll("a").forEach(function (link) {
      link.append(" " + link.getAttribute("href") + " ");
    });
    const have = new Set(words(textOf(box)));
    return text
      .split(/\r\n?|\n/)
      .filter((line) => words(line).some((word) => /https:\/\/|#\d/i.test(word) && !have.has(word)))
      .join("\n");
  }

  // Puts what a paste or a drop carries at `range`: its HTML, cleaned, then
  // any lines of its text that HTML is missing; or its text when the HTML
  // shows none. One too long to send is refused before it's put in, and the
  // box left as it was.
  function insertData(editor, range, data) {
    if (!data) return;
    const form = editor.closest("form");
    const max = Number(form.dataset.maxBytes) || Infinity;
    const text = data.getData("text/plain");
    const html = data.getData("text/html");
    let nodes = html ? nodesOf(html, false, max) : null;
    const over = Boolean(html) && !nodes;
    if (nodes && isBlank(nodes)) nodes = null;
    const plain = nodes ? linesMissing(text, nodes) : text;
    if (over || bytesOf(plain) > max) {
      pasteError(form, "That paste is too long, so it wasn't added; the limit is " + max + " bytes");
      return;
    }
    let tail = null;
    if (!nodes) {
      nodes = plainNodes(plain);
    } else if (plain) {
      tail = document.createElement("div");
      tail.append(plainNodes(plain));
    }
    if (!nodes.hasChildNodes()) return;
    beforeEdit(editor, "");
    insertNodes(editor, range, nodes, tail);
    edited(editor, 0);
  }

  // The selection in the editor, or its end.
  function rangeIn(editor) {
    const sel = window.getSelection();
    if (sel.rangeCount && editor.contains(sel.getRangeAt(0).commonAncestorContainer)) return sel.getRangeAt(0);
    const range = document.createRange();
    range.selectNodeContents(editor);
    range.collapse(false);
    return range;
  }

  function allSelected(editor) {
    const sel = window.getSelection();
    if (!editor.contains(sel.anchorNode)) return false;
    return sel.getRangeAt(0).toString().length === editor.textContent.length;
  }

  function editorOf(e) {
    const el = e.target instanceof Element ? e.target : e.target.parentElement;
    return el && el.closest(EDITOR);
  }

  function onEditor(type, handle) {
    document.addEventListener(
      type,
      function (e) {
        const editor = editorOf(e);
        if (editor) handle(e, editor);
      },
      true
    );
  }

  onEditor("paste", function (e, editor) {
    e.preventDefault();
    insertData(editor, rangeIn(editor), e.clipboardData);
  });
  onEditor("drop", function (e, editor) {
    e.preventDefault();
    let range = null;
    if (document.caretPositionFromPoint) {
      const at = document.caretPositionFromPoint(e.clientX, e.clientY);
      if (at && editor.contains(at.offsetNode)) {
        range = document.createRange();
        range.setStart(at.offsetNode, at.offset);
      }
    } else if (document.caretRangeFromPoint) {
      const at = document.caretRangeFromPoint(e.clientX, e.clientY);
      if (at && editor.contains(at.startContainer)) range = at;
    }
    editor.focus();
    insertData(editor, range || rangeIn(editor), e.dataTransfer);
  });
  // A drop is always put in as new, so a drag from the editor would copy.
  onEditor("dragstart", function (e) {
    e.preventDefault();
  });
  // Following a link here would lose the paste; the list's links are for that.
  ["click", "auxclick"].forEach(function (type) {
    onEditor(type, function (e) {
      if (e.target.closest("a")) e.preventDefault();
    });
  });
  onEditor("beforeinput", function (e, editor) {
    if (e.inputType === "historyUndo" || e.inputType === "historyRedo") {
      e.preventDefault();
      stepHistory(editor, e.inputType === "historyUndo");
    } else if (/^insert(FromPaste|FromDrop|FromYank|Link)/.test(e.inputType)) {
      // Whatever got past the paste and drop events isn't put in raw.
      e.preventDefault();
    } else {
      const typed = /^(insertText|insertCompositionText|deleteContent)/.test(e.inputType);
      // Typing over a selection is a step, so undo brings it back.
      const over = !e.isComposing && !window.getSelection().isCollapsed;
      beforeEdit(editor, typed && !over ? e.inputType : "");
      if (typed) edits.get(editor).run = e.inputType;
      // Emptying the box is quicker done here: the browser takes seconds to
      // delete a long paste.
      if (over && /^(delete|insertText)/.test(e.inputType) && allSelected(editor)) {
        editor.replaceChildren();
        window.getSelection().collapse(editor, 0);
        if (e.inputType !== "insertText") {
          e.preventDefault();
          edited(editor, TYPING_MS);
        }
      }
    }
  });
  onEditor("keydown", function (e, editor) {
    if (!(e.ctrlKey || e.metaKey) || e.altKey) return;
    const key = e.key.toLowerCase();
    const undo = key === "z" && !e.shiftKey;
    if (!undo && key !== "z" && !(key === "y" && !e.shiftKey)) return;
    e.preventDefault();
    stepHistory(editor, undo);
  });
  onEditor("input", function (e, editor) {
    edits.get(editor).pasted = null;
    dropUnseenLinks(editor);
    // Emptied: nothing of the last paste's lists or bold stays.
    if (/^delete/.test(e.inputType) && !editor.textContent) editor.replaceChildren();
    edited(editor, TYPING_MS);
  });

  // Sent once, and checked here first where that saves a round trip; the
  // server checks all of it again.
  document.addEventListener(
    "submit",
    function (e) {
      const form = e.target;
      if (!(form instanceof HTMLFormElement) || !form.closest(INTAKE)) return;
      if (form.classList.contains("pb-paste")) {
        writeFields(form);
        const long = tooLong(form);
        if (long) {
          e.preventDefault();
          e.stopImmediatePropagation();
          pasteError(form, long);
          return;
        }
        form.elements.day.value = localDay();
      } else {
        const input = form.closest(INTAKE).querySelector("#intake-label");
        if (!input.value.trim()) {
          e.preventDefault();
          e.stopImmediatePropagation();
          input.focus();
          say("Name a group");
          return;
        }
      }
      if (spend(form)) {
        e.preventDefault();
        e.stopImmediatePropagation();
        return;
      }
      // GitHub is read now, which can take a while.
      const working = form.dataset.working;
      if (working) {
        intakeLine(form, working, false);
        say(working, true);
      }
    },
    true
  );
  // The status line of a paste card's form: what's being waited for, or why
  // it stopped.
  function intakeLine(form, text, bad) {
    let line = form.querySelector(".pb-working");
    if (!line) {
      line = document.createElement("p");
      line.className = "cost pb-working";
      form.append(line);
    }
    line.setAttribute("role", bad ? "alert" : "status");
    line.textContent = text;
  }
  window.addEventListener("pageshow", function (e) {
    // Coming back, the browser may refill the fields without an input event.
    document.querySelectorAll("form.pb-paste").forEach(function (form) {
      fillEditor(form.querySelector(EDITOR));
      readFilled(form);
    });
    if (!e.persisted) return;
    document.querySelectorAll(INTAKE + " form").forEach(unspend);
  });

  // Ctrl/Cmd-Enter sends the card, from anywhere in it; Esc in a box closes
  // the dialog, or leaves the page. Only the paste box's drops what was typed.
  document.addEventListener(
    "keydown",
    function (e) {
      const card = intakeCard(e.target);
      if (!card || !help.hidden) return;
      if (e.key === "Enter" && (e.ctrlKey || e.metaKey) && !e.altKey) {
        e.preventDefault();
        e.stopPropagation();
        const form = card.querySelector("form");
        const button = form.querySelector("button.go");
        if (e.repeat || Date.now() - shown < SETTLE_MS || (button && button.disabled)) return;
        form.requestSubmit();
        return;
      }
      if (e.key === "Escape" && inTextField(e.target) && !e.repeat) {
        if (e.target === combo.input && combo.menu) return;
        e.preventDefault();
        e.stopPropagation();
        if (!e.target.closest(EDITOR) && keepsTyped(card)) {
          e.target.blur();
          return;
        }
        if (dialogOpen()) closeDialog();
        else go(card.querySelector("#cancel").href);
      }
    },
    true
  );

  // A row's "moves from" says where a PR leaves, so it hides while the
  // group box names that same group.
  function syncMoves(card) {
    const input = card.querySelector("#intake-label");
    const key = input ? input.value.trim().toLowerCase() : "";
    card.querySelectorAll(".pb-moves").forEach(function (moves) {
      moves.hidden = moves.dataset.from.toLowerCase() === key;
    });
  }

  // The preview's boxes decide the button: what it adds and queues, and how
  // many of those are held.
  function recount(card) {
    let adds = 0;
    let queues = 0;
    let held = 0;
    let siblings = 0;
    card.querySelectorAll("input[name=key]:checked").forEach(function (box) {
      adds += Number(box.dataset.adds);
      queues += Number(box.dataset.queues);
      held += Number(box.dataset.held);
      if (box.dataset.sibling) siblings += 1;
    });
    let text = "Add " + plural(adds, "PR", "PRs") + " and queue " + plural(queues, "review", "reviews");
    if (siblings > 0) {
      text += ", plus any reviews the " + siblings + " stack " + (siblings === 1 ? "sibling" : "siblings") + " need";
    }
    card.querySelector(".pb-go").textContent = text;
    card.querySelector("button.go").disabled = adds === 0;
    const ticked = card.querySelectorAll("input[name=key]:checked").length;
    card.querySelector("form").dataset.working =
      "Reading " + plural(ticked, "PR", "PRs") + " from GitHub and adding " + (ticked === 1 ? "it" : "them") + "…";
    const lines = card.querySelector(".pb-lines");
    const say = [];
    if (held > 0) say.push(plural(held, "review", "reviews") + " " + HELD_LINE);
    if (adds === 0) say.push(NONE_LINE);
    lines.replaceChildren.apply(
      lines,
      say.map(function (text) {
        const line = document.createElement("p");
        line.className = "cost";
        line.textContent = text;
        return line;
      })
    );
  }

  // Lists the PRs of a paste box that already has a paste in it.
  function readFilled(form) {
    if (form.elements.text.value || form.elements.html.value) readPaste(form, 0);
  }

  // For a card that has just come into the page: makes a paste card's box an
  // editor and shows its live list, and makes a preview card's group box the script's picker and
  // counts its button.
  function setupIntake(root) {
    root.querySelectorAll(INTAKE + " .pb-found").forEach(function (panel) {
      const form = panel.closest(INTAKE).querySelector("form.pb-paste");
      panel.hidden = false;
      setupEditor(form);
      readFilled(form);
    });
    root.querySelectorAll(INTAKE + '[data-intake="preview"]').forEach(function (card) {
      const input = card.querySelector("#intake-label");
      if (!input || card.dataset.ready) return;
      card.dataset.ready = "true";
      // The script's own list replaces the browser's.
      input.removeAttribute("list");
      input.setAttribute("role", "combobox");
      input.setAttribute("aria-autocomplete", "list");
      input.setAttribute("aria-haspopup", "listbox");
      input.setAttribute("aria-expanded", "false");
      input.setAttribute("aria-controls", "open-menu");
      syncMoves(card);
      recount(card);
    });
  }

  document.addEventListener("change", function (e) {
    const box = e.target;
    const card = box.matches && box.matches("input[name=key]") && box.closest(INTAKE);
    if (card) recount(card);
  });

  document.addEventListener("input", function (e) {
    const card = e.target.matches && e.target.matches("#intake-label") && e.target.closest(INTAKE);
    if (card) syncMoves(card);
  });

  // The group suggestions. Focusing the box lists the open groups and the
  // paste's suggestions; typing filters them. Enter on a highlighted one,
  // or a click, puts it in the box; Tab copies it in to edit; Esc closes
  // the list. An index row's "group" menu's box is the same picker, where
  // picking or Enter adds the PR to the group at once.
  const ROW_BOX = "form.gadd input[name=name]";
  function isLabelBox(el) {
    return Boolean(el && el.matches && el.matches(INTAKE + " #intake-label, " + ROW_BOX));
  }

  function isRowBox(input) {
    return input.matches(ROW_BOX);
  }

  // The names a box offers, and whether one is taken already: the card's
  // box holds it, or the row is in it.
  function pickerNames(input) {
    // A row's box names its list: the open groups of the row's kind.
    const list = isRowBox(input)
      ? document.querySelectorAll("#" + (input.dataset.names || "open-groups") + " option")
      : input.closest(INTAKE).querySelectorAll("#open-labels option");
    return Array.from(list, function (o) {
      return o.value;
    });
  }

  // The script's list replaces the browser's, as on the paste card.
  function setupRowBoxes(root) {
    root.querySelectorAll(ROW_BOX).forEach(function (input) {
      input.removeAttribute("list");
      input.setAttribute("role", "combobox");
      input.setAttribute("aria-autocomplete", "list");
      input.setAttribute("aria-haspopup", "listbox");
      input.setAttribute("aria-expanded", "false");
      input.setAttribute("aria-controls", "open-menu");
    });
  }

  function pickerHas(input, name) {
    if (!isRowBox(input)) return input.value.trim().toLowerCase() === name.trim().toLowerCase();
    const row = input.closest("[data-row]");
    const key = name.trim().toLowerCase();
    return Array.from(row ? row.querySelectorAll("form.gremove[data-group-name]") : []).some(function (form) {
      return form.dataset.groupName.trim().toLowerCase() === key;
    });
  }

  function closeMenu() {
    if (combo.menu) combo.menu.remove();
    combo.menu = null;
    combo.items = [];
    combo.index = -1;
    if (combo.input) {
      combo.input.setAttribute("aria-expanded", "false");
      combo.input.removeAttribute("aria-activedescendant");
    }
  }

  function renderMenu() {
    const input = combo.input;
    const needle = combo.typed ? input.value.trim().toLowerCase() : "";
    combo.items = pickerNames(input).filter(function (name) {
      return !pickerHas(input, name) && name.toLowerCase().includes(needle);
    });
    if (combo.index >= combo.items.length) combo.index = combo.items.length - 1;
    if (combo.items.length === 0) {
      closeMenu();
      return;
    }
    if (!combo.menu) {
      combo.menu = document.createElement("ul");
      combo.menu.className = "pb-menu";
      combo.menu.id = "open-menu";
      combo.menu.setAttribute("role", "listbox");
      (isRowBox(input) ? input.form : input.closest(INTAKE).querySelector(".pb-labels")).append(combo.menu);
    }
    combo.menu.replaceChildren.apply(
      combo.menu,
      combo.items.map(function (name, i) {
        const li = document.createElement("li");
        li.id = "open-option-" + i;
        li.setAttribute("role", "option");
        li.dataset.name = name;
        li.textContent = name;
        if (i === combo.index) {
          li.classList.add("active");
          li.setAttribute("aria-selected", "true");
        }
        return li;
      })
    );
    input.setAttribute("aria-expanded", "true");
    if (combo.index >= 0) {
      input.setAttribute("aria-activedescendant", "open-option-" + combo.index);
      combo.menu.children[combo.index].scrollIntoView({ block: "nearest" });
    } else {
      input.removeAttribute("aria-activedescendant");
    }
  }

  function openMenu(input) {
    if (combo.input !== input) {
      closeMenu();
      combo.input = input;
      combo.typed = false;
    }
    combo.index = -1;
    renderMenu();
  }

  function applyLabel(input, name) {
    if (isRowBox(input)) {
      // Adds the PR to it now; the index comes back saying so, with Undo.
      input.value = name.trim();
      closeMenu();
      input.form.requestSubmit();
      return;
    }
    input.value = name.trim();
    combo.typed = false;
    combo.index = -1;
    closeMenu();
    syncMoves(input.closest(INTAKE));
  }

  document.addEventListener("focusin", function (e) {
    if (isLabelBox(e.target)) openMenu(e.target);
  });
  // A click on the box after Esc closed its list.
  document.addEventListener("click", function (e) {
    if (isLabelBox(e.target) && !combo.menu) openMenu(e.target);
  });
  document.addEventListener("focusout", function (e) {
    if (e.target === combo.input) {
      closeMenu();
      combo.input = null;
    }
  });
  document.addEventListener("input", function (e) {
    if (e.target !== combo.input) return;
    combo.typed = true;
    combo.index = -1;
    renderMenu();
  });
  // Focus stays in the box while a suggestion is clicked.
  document.addEventListener("mousedown", function (e) {
    if (e.target.closest && e.target.closest(".pb-menu")) e.preventDefault();
  });
  document.addEventListener("click", function (e) {
    const option = e.target.closest && e.target.closest(".pb-menu li");
    if (option && combo.input) applyLabel(combo.input, option.dataset.name);
  });
  document.addEventListener(
    "keydown",
    function (e) {
      const input = e.target;
      if (!isLabelBox(input) || e.ctrlKey || e.metaKey || e.altKey) return;
      if (combo.input !== input) openMenu(input);
      const highlighted = combo.menu && combo.index >= 0 ? combo.items[combo.index] : null;
      const step = function (move) {
        e.preventDefault();
        if (!combo.menu) {
          combo.index = -1;
          renderMenu();
        }
        const count = combo.items.length;
        if (count) combo.index = move(combo.index, count);
        renderMenu();
      };
      // In a row's "group" menu the picker's list sits under the box, and
      // Remove above it: the arrows go on to Remove past either end of the
      // list, and Tab, with nothing highlighted, goes to it.
      const menu = input.closest(GROUP_MENU);
      const other = Boolean(menu) && groupMenuItems(menu).length > 1;
      const listed = combo.menu ? combo.items.length : 0;
      const leave = function (by) {
        e.preventDefault();
        e.stopPropagation();
        moveInGroupMenu(menu, input, by);
      };
      switch (e.key) {
        case "ArrowDown":
          if (other && (listed === 0 || combo.index === listed - 1)) leave(1);
          else
            step(function (i, count) {
              return (i + 1) % count;
            });
          break;
        case "ArrowUp":
          if (other && (listed === 0 || combo.index === -1)) leave(-1);
          else if (other && combo.index === 0) {
            e.preventDefault();
            combo.index = -1;
            renderMenu();
          } else
            step(function (i, count) {
              return i <= 0 ? count - 1 : i - 1;
            });
          break;
        case "Tab":
          if (other && (highlighted === null || e.shiftKey)) leave(e.shiftKey ? -1 : 1);
          else if (highlighted !== null && !e.shiftKey) {
            e.preventDefault();
            input.value = highlighted;
            combo.typed = true;
            combo.index = -1;
            closeMenu();
            if (!isRowBox(input)) syncMoves(input.closest(INTAKE));
          }
          break;
        case "Enter":
          // Never sends the card: that is Ctrl/Cmd-Enter's.
          e.preventDefault();
          if (highlighted !== null) applyLabel(input, highlighted);
          else if (input.value.trim()) applyLabel(input, input.value);
          break;
        case "Escape":
          // The first closes the list; a second reaches the card's, or
          // closes a row's menu, before Esc can reach the selection.
          if (combo.menu) {
            e.preventDefault();
            e.stopPropagation();
            closeMenu();
          } else if (menu) {
            e.preventDefault();
            e.stopPropagation();
            input.value = "";
            closeGroupMenu(menu, true);
          }
          break;
      }
    },
    true
  );
  // A row's "group" menu: "Remove from" on a grouped row, then its box,
  // whose focus lists the open groups. Opening it, by a click or `+`,
  // focuses the first. The arrows and Tab move between them, Esc closes
  // it, keeping the row selected (in the box, once its list is closed),
  // and so do a click outside it and the focus leaving it. One is open at
  // a time.
  const GROUP_MENU = "details.gmenu";
  function groupMenuItems(menu) {
    return Array.from(menu.querySelectorAll(".menu input[name=name], .menu form.gremove button"));
  }
  function openGroupMenu(menu) {
    if (menu.open) focusGroupFirst(menu);
    else menu.open = true;
  }
  function focusGroupFirst(menu) {
    const first = groupMenuItems(menu)[0];
    if (first && !first.contains(document.activeElement)) first.focus({ preventScroll: true });
  }
  function closeGroupMenu(menu, refocus) {
    menu.open = false;
    if (refocus) menu.querySelector("summary").focus({ preventScroll: true });
  }
  // From `from`, the summary or one of its items, to the item `by` on,
  // around the ends.
  function moveInGroupMenu(menu, from, by) {
    const items = groupMenuItems(menu);
    if (!items.length) return;
    const at = items.indexOf(from);
    const to = at < 0 ? (by > 0 ? 0 : items.length - 1) : (at + by + items.length) % items.length;
    items[to].focus({ preventScroll: true });
  }
  document.addEventListener(
    "toggle",
    function (e) {
      const menu = e.target;
      if (!(menu instanceof HTMLDetailsElement) || !menu.matches(GROUP_MENU) || !menu.open) return;
      document.querySelectorAll(GROUP_MENU + "[open]").forEach(function (other) {
        if (other !== menu) other.open = false;
      });
      // One the live refresh opened again with the focus in it keeps it.
      const items = menu.querySelector(".menu");
      if (!(items && items.contains(document.activeElement))) focusGroupFirst(menu);
    },
    true
  );
  // A click is outside by where it was pressed, too: the box's list folds
  // as the focus leaves the box, so a press in the menu may let go outside.
  let pressedAt = null;
  // The click that closed a group row's More menu: it folds no group too.
  let dismissed = null;
  document.addEventListener(
    "mousedown",
    function (e) {
      pressedAt = e.target;
    },
    true
  );
  document.addEventListener("click", function (e) {
    document.querySelectorAll(GROUP_MENU + "[open]").forEach(function (menu) {
      if (!menu.contains(e.target) && !menu.contains(pressedAt)) menu.open = false;
    });
    // So does a click outside a group row's More, which shows the row's
    // actions while it's open.
    document.querySelectorAll("[data-group] > .a > details.more[open]").forEach(function (menu) {
      if (menu.contains(e.target) || menu.contains(pressedAt)) return;
      menu.open = false;
      if (e.detail > 0) dismissed = e;
    });
    // A click on More leaves the keys with the row, or Enter would press
    // it again.
    const more = e.detail > 0 && e.target.closest("[data-group] > .a > details.more > summary");
    if (more) more.blur();
  });
  // An open More hid the bar's popover, so one under the mouse as it closes
  // couldn't be placed before.
  document.addEventListener(
    "toggle",
    function (e) {
      if (e.target.matches("details.more") && !e.target.open) document.querySelectorAll(HOVERED).forEach(place);
    },
    true
  );
  // Not when the window loses the focus: it's still open coming back.
  document.addEventListener("focusout", function (e) {
    const menu = e.target.closest && e.target.closest(GROUP_MENU + "[open]");
    if (!menu) return;
    setTimeout(function () {
      if (menu.open && document.hasFocus() && !menu.contains(document.activeElement)) menu.open = false;
    }, 0);
  });
  // The summary's and Remove's keys; the box's are the picker's, above.
  document.addEventListener(
    "keydown",
    function (e) {
      if (e.ctrlKey || e.metaKey || e.altKey || isLabelBox(e.target)) return;
      const menu = e.target.closest && e.target.closest(GROUP_MENU + "[open]");
      if (!menu) return;
      let by = 0;
      if (e.key === "ArrowDown" || (e.key === "Tab" && !e.shiftKey)) by = 1;
      else if (e.key === "ArrowUp" || (e.key === "Tab" && e.shiftKey)) by = -1;
      else return;
      e.preventDefault();
      e.stopPropagation();
      moveInGroupMenu(menu, e.target, by);
    },
    true
  );
  setupIntake(document);
  setupRowBoxes(document);
  document.body.addEventListener("htmx:afterSwap", function () {
    setupRowBoxes(document);
  });

  // What in a row is its own target, so a click there isn't the row's.
  const OWN_TARGET = "a, button, textarea, input, select, label, summary, .rb, .pp, .lbb, .ciopt, .a";
  // On a box's own row, only its actions, its tick and its fold button are:
  // the name and the bar fold the box, as the rest of the row does.
  const OWN_ON_GROUP = "button, input, summary, .a, .pop";
  const groupHeader = (row) => page === "index" && Boolean(row) && row.matches(".lgroup > [data-row]");
  const headerOf = (group) => group.querySelector(":scope > [data-row]");
  // Folds or unfolds the group of the group row `row`, and remembers it.
  function toggleGroup(row) {
    const group = row.closest(".lgroup");
    const open = !isOpen(group);
    setOpen(group, open);
    recordGroup(group, open);
  }
  // Clicking a row, not one of its own targets, selects it, and on a PR's
  // page the comment under the pointer with it; on the index it
  // also opens the PR, as its title does, or folds or unfolds the group, and
  // a middle click or one with Ctrl, Cmd or Shift opens it in a new tab.
  // Dragging to select text does nothing.
  function rowClick(e) {
    const row = e.target.closest("[data-row], .draft") || (page === "pr" ? threadAt(e.target) : null);
    const folds = groupHeader(row);
    if (!row || e.target.closest(folds ? OWN_ON_GROUP : OWN_TARGET)) return;
    if (folds && e.detail > 0) {
      // The press focused the name or the bar, which would take the next
      // Enter, or hold the bar's popover open. A tap has no hover to open
      // that with, so there the bar keeps the focus.
      const active = document.activeElement;
      const tapped = e.pointerType === "touch" && active.matches(".lbb");
      if (row.contains(active) && active.matches("a, .lbb") && !tapped) active.blur();
    }
    if (folds && e.target.closest("a")) {
      // The name is a link for the browser's own ways to open one elsewhere;
      // a plain click on it is the row's, and so is Enter (`detail` 0).
      if (e.button !== 0 || e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
      e.preventDefault();
    }
    const selection = window.getSelection();
    if (!(folds && e.detail === 0) && selection && !selection.isCollapsed && selection.toString().trim()) return;
    const href = (page === "index" || page === "label" || page === "groups") && row.dataset.href;
    if (e.type === "auxclick") {
      if (e.button !== 1 || !href) return;
      e.preventDefault();
      window.open(href, "_blank", "noopener");
      return;
    }
    if (e.button !== 0) return;
    if (href && (e.ctrlKey || e.metaKey || e.shiftKey)) {
      window.open(href, "_blank", "noopener");
      return;
    }
    lists().forEach(function (list, i) {
      if (list.contains(row)) {
        focus = i;
        selected[i] = idOf(row);
      }
    });
    // Enter on a name is no pointer, and a tap has no hover to show the
    // actions.
    const said = page === "pr" && e.target.closest("[data-comment]");
    comment = said ? { row: idOf(row), id: said.dataset.comment } : null;
    clicked = e.detail > 0 && e.pointerType !== "touch" ? idOf(row) : null;
    if (folds) {
      if (!e.altKey && dismissed !== e) toggleGroup(row);
      draw(false);
      return;
    }
    draw(false);
    if (href && !e.altKey) go(href);
  }
  // The second press of a double click would select a word of the row, and
  // its click would then fold nothing.
  document.addEventListener("mousedown", function (e) {
    if (e.detail < 2 || e.button !== 0) return;
    if (groupHeader(e.target.closest("[data-row]")) && !e.target.closest(OWN_ON_GROUP)) e.preventDefault();
  });
  document.addEventListener("click", rowClick);
  document.addEventListener("auxclick", rowClick);
  // Copy buttons put their command on the clipboard.
  document.addEventListener("click", function (e) {
    const button = e.target.closest("button[data-copy]");
    if (!button) return;
    const source = document.querySelector(button.dataset.copy);
    if (!source || !navigator.clipboard) {
      say("Select the command and copy it");
      return;
    }
    navigator.clipboard.writeText(source.textContent.trim()).then(
      function () {
        say("Copied");
      },
      function () {
        say("Couldn't copy; select the command and copy it");
      }
    );
  });
  // Copy for Slack: the server's plain and HTML text onto the clipboard, as
  // text read from the page and never inserted into it as markup.
  function showSlackCopy(root) {
    root.querySelectorAll("[data-slack-copy]").forEach(function (b) {
      b.hidden = false;
    });
  }
  // The index rows ticked to be copied together, by key. They outlast the
  // refresh, and leaving the page and coming back in this tab; a row that's
  // gone loses its tick.
  const TICKS_KEY = "sanic-review.ticks";
  const ticks = new Set();
  function readTicks() {
    try {
      const stored = JSON.parse(window.sessionStorage.getItem(TICKS_KEY));
      if (Array.isArray(stored)) stored.forEach((key) => ticks.add(String(key)));
    } catch (err) {
      // Garbled, or no storage: nothing is ticked.
    }
  }
  // The rows a copy from `row`, or from none, takes: it and, on the index,
  // the ticked, in the page's order whatever order they were ticked in.
  function chosen(row) {
    if (page !== "index") return row ? [row] : [];
    return copyRows().filter((r) => r === row || ticks.has(idOf(r)));
  }
  // Whether `row` has PRs to copy. A group of only approved PRs that Your PRs
  // hides carries its name in place of its text.
  const copyable = (row) => !row.querySelector(".slack-none");
  const groupsIn = (n) => n + (n === 1 ? " group" : " groups");
  // Puts the ticks on the rows as they stand, says how many a copy takes
  // on each row's button, and keeps them for this tab.
  function drawTicks() {
    if (page !== "index") return;
    const all = copyRows();
    const keys = all.map(idOf);
    ticks.forEach(function (key) {
      if (!keys.includes(key)) ticks.delete(key);
    });
    all.forEach(function (row) {
      const box = row.querySelector(".gtick");
      box.hidden = false;
      box.checked = ticks.has(idOf(row));
      const n = chosen(row).filter(copyable).length;
      const words = row.querySelector("[data-slack-copy]").firstChild;
      words.textContent = n > 1 ? "Copy " + groupsIn(n) : "Copy for Slack";
    });
    const bar = document.getElementById("ticks");
    bar.hidden = ticks.size === 0;
    const said = groupsIn(ticks.size) + " ticked";
    const line = bar.querySelector(".say");
    // Only when it changes, so a refresh isn't read out again.
    if (line.textContent !== said) line.textContent = said;
    try {
      window.sessionStorage.setItem(TICKS_KEY, JSON.stringify(Array.from(ticks)));
    } catch (err) {
      // The ticks last as long as the page.
    }
  }
  function setTick(row, on) {
    if (on) ticks.add(idOf(row));
    else ticks.delete(idOf(row));
    drawTicks();
  }
  function untick() {
    ticks.clear();
    drawTicks();
  }
  document.addEventListener("change", function (e) {
    if (!e.target.matches || !e.target.matches(".gtick")) return;
    setTick(e.target.closest("[data-copy]"), e.target.checked);
  });
  document.addEventListener("click", function (e) {
    if (e.target.closest("[data-untick]")) untick();
    else if (e.target.closest("[data-copy-ticked]")) copyForSlack(null);
    // A click on a box leaves the keys with the lists.
    else if (e.detail > 0 && e.target.matches(".gtick")) e.target.blur();
  });
  if (page === "index") readTicks();
  drawTicks();
  showSlackCopy(document);
  document.body.addEventListener("htmx:afterSwap", function () {
    showSlackCopy(document);
    drawTicks();
  });
  // One post of `rows`' text, as the server wrote each: a group's as it is,
  // the ungrouped PRs' under a heading when there are others. One with
  // typed bullets has the rest use them too, and a break between two, since
  // the first may end with a quote and Slack merges two in a row.
  function slackText(rows) {
    const text = function (row, name) {
      const el = row.querySelector(".slack-" + name);
      return el ? el.textContent : null;
    };
    const several = rows.length > 1;
    const head = (row, name) => (several && text(row, name)) || "";
    const typed = several && rows.some((row) => text(row, "typed") === null);
    return {
      plain: rows.map((row) => head(row, "head-plain") + text(row, "plain")).join("\n"),
      html: rows
        .map((row) => head(row, "head-html") + ((typed && text(row, "typed")) || text(row, "html")))
        .join(typed ? "<br>" : ""),
    };
  }
  // The latest copy asked for: one it overtakes neither writes nor says
  // anything.
  let copies = 0;
  // How long a past group's page may take to answer.
  const COPY_LIMIT_MS = 10000;
  // Copy for Slack on a past group's row, which has no text of its own: the
  // table has any number of them, so theirs is read from the group's page,
  // only when it's asked for. The clipboard is handed the text to come,
  // since a write that starts once it's here may be too late after the click.
  function copyFrom(href) {
    const ask = ++copies;
    if (!navigator.clipboard) {
      say("Copy failed");
      return;
    }
    say("Copying…", true);
    let why = "Copy failed";
    const control = new AbortController();
    const timer = setTimeout(function () {
      why = "Copy failed: no answer in time; try again";
      control.abort();
    }, COPY_LIMIT_MS);
    const copy = fetch(href, { credentials: "same-origin", signal: control.signal })
      .then(function (resp) {
        if (resp.status === 404) why = "Copy failed: that group is gone";
        if (!resp.ok) throw new Error(String(resp.status));
        return resp.text();
      })
      .then(function (text) {
        const acts = new DOMParser().parseFromString(text, "text/html").getElementById("lb-acts");
        if (!acts) throw new Error("no text");
        if (!copyable(acts)) {
          const name = acts.querySelector(".slack-none").textContent;
          why = "Nothing copied: every PR in " + name + " is approved, and Your PRs hides those";
          throw new Error("nothing to copy");
        }
        // Refusing the text is what keeps it off the clipboard.
        if (ask !== copies) throw new Error("overtaken");
        return slackText([acts]);
      })
      .finally(() => clearTimeout(timer));
    const blob = (name, type) => copy.then((c) => new Blob([c[name]], { type: type }));
    let written;
    try {
      written =
        typeof ClipboardItem === "undefined" || !navigator.clipboard.write
          ? copy.then((c) => navigator.clipboard.writeText(c.plain))
          : navigator.clipboard.write([
              new ClipboardItem({
                "text/plain": blob("plain", "text/plain"),
                "text/html": blob("html", "text/html"),
              }),
            ]);
    } catch (err) {
      written = Promise.reject(err);
    }
    // Waits for the text too, so a failure to read it is what's said.
    Promise.all([copy, written]).then(
      function () {
        if (ask === copies) say("Copied");
      },
      function () {
        if (ask === copies) say(why);
      }
    );
  }
  // The text the rows' actions carry: `row`'s, a group page's or an index
  // row's, with the ticked index rows'.
  function copyForSlack(row) {
    if (row && row.dataset.copyFrom) {
      copyFrom(row.dataset.copyFrom);
      return;
    }
    const ask = ++copies;
    const all = chosen(row);
    const rows = all.filter(copyable);
    const names = all.filter((r) => !copyable(r)).map((r) => r.querySelector(".slack-none").textContent);
    const skipped =
      names.length > 0 &&
      "every PR in " + names.join(", ") + " is approved, and Your PRs hides those";
    if (skipped && !rows.length) {
      say("Nothing copied: " + skipped);
      return;
    }
    if (!rows.length || !navigator.clipboard) {
      say("Copy failed");
      return;
    }
    const copy = slackText(rows);
    let written;
    try {
      written =
        typeof ClipboardItem === "undefined" || !navigator.clipboard.write
          ? navigator.clipboard.writeText(copy.plain)
          : navigator.clipboard.write([
              new ClipboardItem({
                "text/plain": new Blob([copy.plain], { type: "text/plain" }),
                "text/html": new Blob([copy.html], { type: "text/html" }),
              }),
            ]);
    } catch (err) {
      say("Copy failed");
      return;
    }
    written.then(
      function () {
        if (ask !== copies) return;
        const said = all.length > 1 ? "Copied " + groupsIn(rows.length) : "Copied";
        say(skipped ? said + "; skipped " + groupsIn(names.length) + ": " + skipped : said);
      },
      function () {
        if (ask === copies) say("Copy failed");
      }
    );
  }
  document.addEventListener("click", function (e) {
    const button = e.target.closest("button[data-slack-copy]");
    if (button) copyForSlack(button.closest("[data-copy], #lb-acts"));
  });
  // Coming back to a page after confirming in its dialog finds it closed,
  // not showing a spent card.
  window.addEventListener("pageshow", function (e) {
    if (e.persisted && dialogOpen()) closeDialog();
    // What's typed from here on hasn't been sent.
    document.querySelectorAll("form[data-landed]").forEach(function (form) {
      if (form.id === "review-any") form.reset();
      delete form.dataset.landed;
    });
    // Back to a page that was left in the middle of an action.
    if (e.persisted) acting = false;
  });
  // Whether `form` was sent already; if not, it is now, and its buttons
  // stop taking presses.
  function spend(form) {
    if (form.dataset.sent) return true;
    form.dataset.sent = "true";
    form.querySelectorAll("button").forEach(function (b) {
      b.disabled = true;
    });
    return false;
  }
  function unspend(form) {
    delete form.dataset.sent;
    form.querySelectorAll(".pb-working").forEach(function (line) {
      line.remove();
    });
    form.querySelectorAll("button").forEach(function (b) {
      b.disabled = false;
    });
  }
  // A confirm is sent once: a second click or `y` would replace the result
  // page with "Not posted", or post a second empty approval.
  function sendOnce(form) {
    // A review's is sent by `sendReview`, below.
    if (!form || form.closest("#submitpreview")) return;
    form.addEventListener("submit", function (e) {
      if (spend(form)) e.preventDefault();
    });
  }
  // In-place forms are sent once by `sendInPlace`, which htmx swaps can't
  // unhook as they would a listener on the form.
  document.addEventListener("submit", sendInPlace);

  // Whether a Refresh now is under way, as its button shows it: from the
  // click until the server says the sync it asked for is over, which the
  // answer to the click and each heartbeat's do. `asking` counts the clicks
  // not yet answered, and `answers` those that were, so a heartbeat that
  // may have left before a click reached the server doesn't undo it,
  // whether it's answered or fails.
  const refreshing = {
    asking: 0,
    answers: 0,
    // Said to a screen reader only as it changes; `words` say how it ended.
    show: function (on, words) {
      const form = document.getElementById("refresh-now");
      if (!form || form.classList.contains("refreshing") === on) return;
      form.classList.toggle("refreshing", on);
      const said = document.getElementById("refresh-said");
      if (said) said.textContent = on ? "refreshing from GitHub" : words;
    },
    asked: function () {
      refreshing.asking += 1;
      refreshing.show(true);
    },
    answered: function (on, words) {
      refreshing.asking -= 1;
      refreshing.answers += 1;
      // Another click still waits on its answer, which settles it.
      refreshing.show(on || refreshing.asking > 0, words);
    },
    // What a heartbeat heard, or that it failed; `answers` is how many
    // clicks had been answered as it left.
    beat: function (on, words, answers) {
      if (!refreshing.asking && refreshing.answers === answers) refreshing.show(on, words);
    },
  };

  // Refresh now: sent in place, and the server's answer said.
  document.addEventListener("submit", function (e) {
    const form = e.target;
    if (e.defaultPrevented || form.id !== "refresh-now") return;
    e.preventDefault();
    const data = new FormData(form);
    data.delete("back");
    refreshing.asked();
    send(
      form,
      data,
      function (resp, answer) {
        const words = resp.ok ? answer.body.textContent : trouble(resp, answer);
        refreshing.answered(resp.ok && resp.headers.get("x-sanic-refreshing") === "1", words);
        say(words);
      },
      // Lost or late, the answer may be to an ask the server took: the next
      // heartbeat says whether it did.
      function () {
        const words = "No answer to Refresh now, so it may not have started.";
        refreshing.answered(false, words);
        say(words);
      }
    );
  });

  const confirmForm = page === "confirm" && document.getElementById("confirm");
  if (confirmForm && !("inPlace" in confirmForm.dataset)) sendOnce(confirmForm);
  // A form marked data-resend is safe to send again, so coming back to it
  // (say, to fix what was refused) takes it afresh.
  if (confirmForm && "resend" in confirmForm.dataset) {
    window.addEventListener("pageshow", function () {
      unspend(confirmForm);
    });
  }
  // htmx doesn't swap in error pages, so say something went wrong.
  document.body.addEventListener("htmx:responseError", function (e) {
    say("That failed (" + e.detail.xhr.status + "); reload the page to see why.");
  });
  // A saved effort swaps nothing in, so say it took.
  document.body.addEventListener("htmx:afterRequest", function (e) {
    const form = e.detail.elt;
    if (!e.detail.successful || !(form instanceof HTMLFormElement) || !form.matches("form.effort")) return;
    const option = form.querySelector("select").selectedOptions[0];
    say((option ? option.textContent : "Effort") + " saved; it applies from the next review that starts.");
  });
  // The disclosures you've unfolded, by id: the index's refresh swaps them
  // in closed, so they're unfolded again as you left them.
  const unfolded = new Set();
  document.addEventListener(
    "toggle",
    function (e) {
      const group = e.target;
      if (!(group instanceof HTMLDetailsElement) || !group.matches("details.fmore[id], details.fdd[id], details#fwindow, details.wmenu[id], details.runctx[id], #threads-resolved")) return;
      if (wide.matches && group.matches("details.fdd")) return;
      if (group.open) unfolded.add(group.id);
      else unfolded.delete(group.id);
    },
    true
  );
  // An index row's `.claude` warning, folded under its lead's chip: the
  // chip opens and folds it. The refresh brings them back folded, so the
  // ones you opened, by id, open again, and a chip that had the focus,
  // or its lead that `d` focused, gets it back, so Enter still presses it.
  const holdsOpen = new Set();
  let holdFocus = null;
  let holdLead = false;
  function showHold(chip, box, open) {
    box.hidden = !open;
    chip.setAttribute("aria-expanded", String(open));
  }
  function holdChip(box) {
    const row = box.closest("[data-row]");
    return row && row.querySelector("button[data-hold-toggle]");
  }
  document.addEventListener("click", function (e) {
    const chip = e.target.closest && e.target.closest("button[data-hold-toggle]");
    const box = chip && document.getElementById(chip.getAttribute("aria-controls"));
    if (!box) return;
    const open = box.hidden;
    showHold(chip, box, open);
    if (open) holdsOpen.add(box.id);
    else holdsOpen.delete(box.id);
  });
  document.body.addEventListener("htmx:beforeSwap", function () {
    const active = document.activeElement;
    holdLead = Boolean(active && active.matches && active.matches(".pp"));
    const chip = holdLead ? active.querySelector("button[data-hold-toggle]") : active;
    holdFocus = chip && chip.matches && chip.matches("button[data-hold-toggle]") ? chip.getAttribute("aria-controls") : null;
  });
  document.body.addEventListener("htmx:afterSwap", function () {
    holdsOpen.forEach(function (id) {
      const box = document.getElementById(id);
      const chip = box && holdChip(box);
      // Gone, or no longer folded under a chip: forgotten, so it doesn't
      // open by itself when it comes back.
      if (!chip) holdsOpen.delete(id);
      else showHold(chip, box, true);
    });
    const box = holdFocus && document.getElementById(holdFocus);
    const chip = box && holdChip(box);
    const back = chip && (holdLead ? chip.closest(".pp") : chip);
    if (back && back !== document.activeElement) back.focus({ preventScroll: true });
    holdFocus = null;
  });
  // The facet sections on a wide window start open, and the refresh brings
  // them back closed; the ones you folded, by id, stay folded.
  const folded = new Set();
  const sections = () => document.querySelectorAll("details.fdd[id]");
  function openSections() {
    if (!wide.matches) return;
    sections().forEach(function (section) {
      if (!folded.has(section.id)) section.open = true;
    });
  }
  // A click on the heading folds or unfolds it, as the script's own opening
  // and closing don't.
  document.addEventListener("click", function (e) {
    const heading = e.target.closest && e.target.closest("details.fdd[id] > summary");
    if (!heading || !wide.matches) return;
    const section = heading.parentElement;
    if (section.open) folded.add(section.id);
    else folded.delete(section.id);
  });
  // Narrow windows start with every dropdown closed. Headless Chrome
  // reports a brief narrow window while it captures a tall screenshot, so
  // the match is read again before they close.
  wide.addEventListener("change", function () {
    if (wide.matches) openSections();
    else
      setTimeout(function () {
        if (wide.matches) return;
        sections().forEach(function (section) {
          section.open = false;
          unfolded.delete(section.id);
        });
      }, 100);
  });
  openSections();
  // A popover v, d or Tab opened, by its id, so the refresh can open it
  // again on the row that comes back.
  let reopen = null;
  // Each list's rows as they were before the index's lists swap, so a
  // selected PR the swap takes away passes to the nearest one left.
  let before = null;
  // The filter box, queue button, group page control or top bar link
  // that had focus, by its id (the top bar's `ai` link, or a link in its
  // details, keeps them open): htmx puts focus back before the groups
  // unfold, and K or J needs the same button under the cursor to walk a
  // run without chasing it.
  let refocus = null;
  // Where the focus was in a part a swap replaces, for one with no id or
  // that's gone: see `focusLost`.
  let lostFocus = null;
  // A row's "group" menu open as the index's lists swap, with what's
  // typed in its box; see `menuState`.
  let groupMenuOpen = null;
  // The More menu of a group's actions open as the lists swap: where it
  // is, as a selector, and whether the focus is in it.
  let moreOpen = null;
  let moreFocused = false;
  // A group's More menu, among its actions on the index or its page, and
  // where it is.
  const GROUP_MORE = ":is([data-group] > .a, #lb-acts) > details.more";
  function moreOf(menu) {
    if (menu.closest("#lb-acts")) return "#lb-acts";
    return '[data-group="' + menu.closest("[data-group]").dataset.group + '"]';
  }
  // What can take the focus in a row or part, in order.
  const FOCUSABLE =
    "a[href], button:not([disabled]), input:not([disabled]):not([type=hidden]), select, textarea, summary, [tabindex]";
  // The same, disabled ones too: a place counts them, so it stays the
  // same control's when one before it is disabled or enabled.
  const PLACES = "a[href], button, input:not([type=hidden]), select, textarea, summary, [tabindex]";
  // Where `active` is in `part`: its id, its row's key, and its place
  // among the row's (or, outside a row, the part's) controls.
  function focusAt(active, part) {
    const row = active.closest("[data-row][data-key]");
    const scope = row && part.contains(row) ? row : part;
    return {
      id: active.id || null,
      part: part.id || null,
      key: row ? row.dataset.key : null,
      index: Array.from(scope.querySelectorAll(PLACES)).indexOf(active),
    };
  }
  // Focuses `el`, which may be among a row's actions, and says whether it
  // took. A row's actions come back from a swap hidden until it's
  // hovered, selected or focused (its selection is marked only later),
  // and a hidden control can't take the focus, so the row is marked
  // hovered while it does; once it's focused, the focus shows them.
  function took(el) {
    if (!el) return false;
    const row = el.closest(".ib");
    const marked = Boolean(row) && !row.classList.contains("hov");
    if (marked) row.classList.add("hov");
    el.focus({ preventScroll: true });
    if (marked) row.classList.remove("hov");
    return document.activeElement === el;
  }
  // Puts the focus back where `at` says, when the swap dropped it on the
  // page: the same control, by id or by its place in its row, else the
  // row's first control, else the part itself.
  function focusLost(at) {
    const active = document.activeElement;
    if (active && active !== document.body && active.isConnected) return;
    const part = at.part && document.getElementById(at.part);
    if (!part) return;
    const byId = at.id && document.getElementById(at.id);
    if (byId && part.contains(byId) && byId.matches(FOCUSABLE) && took(byId)) return;
    const row =
      at.key &&
      Array.from(part.querySelectorAll("[data-row][data-key]")).find(function (r) {
        return r.dataset.key === at.key;
      });
    const items = Array.from((row || part).querySelectorAll(PLACES));
    // A place in a row that's gone says nothing about the part's controls.
    const same = row || !at.key ? items[at.index] : null;
    if (took(same)) return;
    // Disabled now, like a queued run's up at the top, it leaves the focus
    // on the part: another of the row's controls would take the next key
    // meant for it.
    if (row && !(same && same.disabled) && items.some(took)) return;
    if (!part.hasAttribute("tabindex")) part.setAttribute("tabindex", "-1");
    part.focus({ preventScroll: true });
  }
  // An open row "group" menu: its row, which of its items has the focus,
  // and its box's text, caret and list.
  function menuState(menu) {
    const row = menu.closest("[data-row][data-key]");
    const box = menu.querySelector(ROW_BOX);
    const active = document.activeElement;
    let focus = null;
    if (box && active === box) focus = "box";
    else if (active && active.matches && menu.contains(active)) {
      focus = active.matches("form.gremove button") ? "remove" : active.matches(".gadd-go") ? "go" : "menu";
    }
    return {
      key: row ? row.dataset.key : null,
      value: box ? box.value : "",
      start: box ? box.selectionStart : null,
      end: box ? box.selectionEnd : null,
      direction: box ? box.selectionDirection : null,
      focus: focus,
      list: Boolean(box && combo.input === box && combo.menu),
      typed: combo.typed,
      // By name: the reread may bring other names, and Enter adds the one
      // highlighted.
      highlighted: combo.menu && combo.index >= 0 ? combo.items[combo.index] : null,
    };
  }
  // Opens the "group" menu on the row `state` was taken from, as it was.
  function reopenMenu(state) {
    const row =
      state.key &&
      Array.from(document.querySelectorAll("#panes [data-row][data-key]")).find(function (r) {
        return r.dataset.key === state.key;
      });
    const menu = row && row.querySelector(GROUP_MENU);
    if (!menu) return;
    const box = menu.querySelector(ROW_BOX);
    if (box) box.value = state.value;
    // Focus first: the menu's opening only moves it to its first item
    // when it isn't in the menu already.
    const at = {
      box: box,
      remove: menu.querySelector("form.gremove button"),
      go: menu.querySelector(".gadd-go"),
      menu: menu.querySelector(".menu"),
    }[state.focus];
    menu.open = true;
    const to = at || (state.focus ? box : null);
    if (!took(to)) return;
    if (to === box) {
      if (state.start !== null) box.setSelectionRange(state.start, state.end, state.direction || "none");
      combo.typed = state.typed;
      combo.index = -1;
      if (state.list) {
        renderMenu();
        const index = state.highlighted === null ? -1 : combo.items.indexOf(state.highlighted);
        if (index >= 0) {
          combo.index = index;
          renderMenu();
        }
      } else {
        closeMenu();
      }
    }
  }
  document.body.addEventListener("htmx:beforeSwap", function (e) {
    noteHovered();
    const active = document.activeElement;
    reopen = popover(active) ? active.getAttribute("aria-describedby") : null;
    const queue = document.getElementById("queue");
    const group = document.getElementById("group");
    const keep =
      active &&
      active.id &&
      (active.closest("#filter") ||
        queue?.contains(active) ||
        group?.contains(active) ||
        active.closest("#counts"));
    refocus = keep ? active.id : null;
    const target = e.detail.target;
    const swaps = e.detail.shouldSwap;
    lostFocus = swaps && target && active && target.contains(active) ? focusAt(active, target) : null;
    // A group's More menu, open as the lists swap, opens again, however
    // it was opened.
    const menu = document.querySelector(GROUP_MORE + "[open]");
    moreOpen = menu ? moreOf(menu) : null;
    moreFocused = Boolean(menu && menu.contains(active));
    // No reread waits on hover or focus: the queue, a group page and the
    // index swap at once, and the live refresh guards the clicks a reflow
    // would misdirect. A row's "group" menu, open as the index's lists
    // swap, opens again on its row, with what was typed in it.
    const panes = page === "index" && target && target.id === "panes";
    const open = panes ? target.querySelector(GROUP_MENU + "[open]") : null;
    groupMenuOpen = open && swaps ? menuState(open) : null;
    if (panes && e.detail.shouldSwap) {
      before = lists().map(function (list) {
        return rows(list).map(idOf);
      });
    }
  });
  // A selected PR that's gone, filtered out or archived, passes to the
  // next row still shown in its list, else the one before it, else the
  // list's first.
  function keepNearest(old) {
    lists().forEach(function (list, i) {
      if (selected[i] === undefined) return;
      const now = rows(list).map(idOf);
      if (now.indexOf(selected[i]) >= 0) return;
      const was = old[i] || [];
      const at = was.indexOf(selected[i]);
      const around = was.slice(at + 1).concat(was.slice(0, Math.max(at, 0)).reverse());
      const next = around.find(function (key) {
        return now.indexOf(key) >= 0;
      });
      selected[i] = next !== undefined ? next : now[0];
    });
  }
  document.body.addEventListener("htmx:afterSwap", function (e) {
    openSections();
    applyGroups();
    unfolded.forEach(function (id) {
      const group = document.getElementById(id);
      // A window menu the refresh dropped (its note has nothing to say) is
      // forgotten, so it doesn't open by itself when the note comes back.
      if (!group && id.startsWith("wmenu-")) unfolded.delete(id);
      if (group && !(wide.matches && group.matches("details.fdd"))) group.open = true;
    });
    let was = refocus && document.getElementById(refocus);
    // An unticked pick for the other tab comes back hidden; stay in the toolbar.
    if (was && was.closest("#facets") && !was.getClientRects().length) was = document.getElementById("fq");
    if (was && !was.disabled && was !== document.activeElement) was.focus({ preventScroll: true });
    refocus = null;
    if (groupMenuOpen) reopenMenu(groupMenuOpen);
    groupMenuOpen = null;
    if (moreOpen) {
      const menu = document.querySelector(moreOpen + " details.more");
      if (menu) {
        menu.open = true;
        if (moreFocused) menu.querySelector("summary").focus({ preventScroll: true });
      }
      moreOpen = null;
    }
    localTimes(e.detail.target.isConnected ? e.detail.target : document);
    const pop = reopen && document.getElementById(reopen);
    const opener = pop && pop.closest(OPENERS);
    if (opener) opener.focus({ preventScroll: true });
    reopen = null;
    // Whatever had the focus in the swapped part and is gone leaves it
    // on the same control, else its row, else the part, not the page.
    if (lostFocus) focusLost(lostFocus);
    lostFocus = null;
    // One shown by hover came back unpinned, so the row would clip it.
    document.querySelectorAll(HOVERED).forEach(place);
    applyHovered();
    // The lists reread as things change; mark the selection now, before
    // the browser paints the new rows, or it blinks out until they settle.
    if (before) keepNearest(before);
    before = null;
    draw(false);
  });
  // Settling hands a row with an id its served class back, without the
  // selection, so mark it again; this runs before the next paint too.
  // A group (`.lgroup`, with an id) likewise comes back unfolded, so its
  // fold is put back, and a popover (with an id) comes back unplaced, so
  // the focused or hovered one is placed again, and the `.hov` marks put
  // back on rows with an id.
  // A PR page's draft card comes back alone, so its tally is recounted.
  // A PR page's resolved threads (with an id) come back folded as well.
  document.body.addEventListener("htmx:afterSettle", function () {
    const resolved = unfolded.has(RESOLVED) && document.getElementById(RESOLVED);
    if (resolved) resolved.open = true;
    applyGroups();
    draw(false);
    applyHovered();
    const focused = popover(document.activeElement);
    if (focused) place(focused);
    document.querySelectorAll(HOVERED).forEach(place);
    retally();
  });

  // The PR page's view of its drafts, remembered for this browser: a
  // page asked for without one shows the one you last picked, and the
  // URL says which, so a link to it shows the same. Only a page with
  // drafts, whose tabs carry data-remember, follows or sets it: any
  // other opens on its status panel, where a review is started.
  const VIEW_KEY = "sanic-review.view";
  function remembered(key) {
    try {
      return window.localStorage.getItem(key);
    } catch (err) {
      return null;
    }
  }
  function remember(key, value) {
    try {
      window.localStorage.setItem(key, value);
    } catch (err) {
      // Private windows may refuse; it's only a convenience.
    }
  }
  // The index's groups, folded or open, remembered for this browser by id:
  // a map of id to open. The in-memory copy is the truth, so the refresh
  // keeps a fold even where storage refuses writes.
  const GROUPS_KEY = "sanic-review.groups";
  const groupState = Object.create(null);
  // Reads a stored value into the map, keeping only boolean entries.
  function readGroups(text) {
    try {
      const stored = JSON.parse(text);
      if (!stored || typeof stored !== "object" || Array.isArray(stored)) return;
      Object.keys(stored).forEach(function (id) {
        if (typeof stored[id] === "boolean") groupState[id] = stored[id];
      });
    } catch (err) {
      // A garbled value means the server's defaults.
    }
  }
  readGroups(remembered(GROUPS_KEY));
  // The group `z` last folded, so `z` can unfold it once folding has dropped the selection.
  let lastFolded = null;
  // The filter on the lists as they are on the page, not one still being
  // fetched, or undefined with none; and what you've folded or unfolded under
  // it, by id, which lasts until it changes.
  const filterOn = () => document.getElementById("panes")?.dataset.filtered;
  let foldsUnder = filterOn();
  const filterFolds = new Map();
  function recordGroup(group, open) {
    // A group you fold or unfold yourself stays as you left it.
    peeked.delete(group.id);
    if (filterOn() !== undefined) {
      filterFolds.set(group.id, open);
      return;
    }
    groupState[group.id] = open;
    remember(GROUPS_KEY, JSON.stringify(groupState));
  }
  function holdsSelected(group) {
    return Array.from(group.querySelectorAll(".lmembers [data-row]")).some(function (row) {
      return selected.includes(idOf(row));
    });
  }
  // Whether a box has a row. A part of Ungrouped is there only when it does.
  const hasRows = (group) => group.matches("details") || Boolean(group.querySelector(".lmembers [data-row]"));
  // The groups of PRs open on this page, by id, though you haven't said.
  // Those open only for a filter aren't among them.
  const keptOpen = new Set();
  // Whether one you've left alone is open. One with nothing that needs you
  // starts folded, but never on the PR you've selected, and once open it
  // stays so until the next load, or a refresh would shut what you're reading.
  function opensItself(group) {
    const starts = !group.matches("[data-starts-folded]");
    if (filterOn() !== undefined) return starts;
    const open = starts || keptOpen.has(group.id) || holdsSelected(group);
    if (open) keptOpen.add(group.id);
    return open;
  }
  function applyGroups() {
    const filter = filterOn();
    if (filter !== foldsUnder) {
      // Another filter, or none: the folds under the last one go with it,
      // and so does what motion opened for now.
      foldsUnder = filter;
      filterFolds.clear();
      peeked.clear();
    }
    document.querySelectorAll("details.grp[id], .lgroup[id]").forEach(function (group) {
      // What a filter finds is in view, even in a box you'd folded before it.
      if (filterFolds.has(group.id)) setOpen(group, filterFolds.get(group.id));
      else if (filter !== undefined && hasRows(group)) setOpen(group, true);
      else if (typeof groupState[group.id] === "boolean") setOpen(group, groupState[group.id]);
      else if (group.matches(".lgroup")) setOpen(group, opensItself(group));
      // The refresh swaps a group motion opened in folded; the selection is still in it.
      if (peeked.has(group.id)) setOpen(group, true);
    });
  }
  if (page === "index") {
    // A click or Enter/Space on the heading is the user's choice; the
    // script's own opening and closing don't count.
    document.addEventListener("click", function (e) {
      if (e.defaultPrevented) return;
      // A group row's fold button.
      const fold = e.target.closest && e.target.closest(".lgroup .gfold");
      if (fold) {
        const group = fold.closest(".lgroup");
        const open = !isOpen(group);
        setOpen(group, open);
        recordGroup(group, open);
        // Kept, the focus would keep the row's actions out after the mouse.
        if (e.detail > 0) fold.blur();
        draw(false);
        return;
      }
      const heading = e.target.closest && e.target.closest("details.grp[id] > summary");
      if (!heading) return;
      // The click lands before the toggle, so the group's state is still the old one.
      const group = heading.parentElement;
      recordGroup(group, !group.open);
    });
    window.addEventListener("storage", function (e) {
      if (e.key !== GROUPS_KEY) return;
      readGroups(e.newValue);
      applyGroups();
    });
    applyGroups();
  }
  // The index's tab, the list you move in, remembered the same way; the
  // page's style shows only the list named on <html>, which refreshes keep.
  const LIST_KEY = "sanic-review.list";
  function markTabs() {
    const shown = document.documentElement.dataset.tab;
    document.querySelectorAll(".tab[data-tab]").forEach(function (tab) {
      tab.setAttribute("aria-pressed", String(tab.dataset.tab === shown));
    });
    // While only what needs you shows, the open tab's chip shows all again and
    // the other's switches to its tab: each says which, and links to it.
    document.querySelectorAll("a[data-needs][data-there]").forEach(function (chip) {
      const { here, there, hereHref, thereHref } = chip.dataset;
      const open = chip.dataset.needs === shown;
      const [was, is] = open ? [there, here] : [here, there];
      chip.title = chip.title.replace(was, is);
      chip.setAttribute("aria-label", chip.getAttribute("aria-label").replace(was, is));
      chip.setAttribute("href", open ? hereHref : thereHref);
    });
  }
  function showTab(i) {
    const list = lists()[i];
    if (!list) return;
    focus = i;
    document.documentElement.dataset.tab = list.id;
    markTabs();
  }
  function setTab(i) {
    showTab(i);
    remember(LIST_KEY, document.documentElement.dataset.tab);
    draw(true);
  }
  if (page === "index") {
    const saved = remembered(LIST_KEY);
    const at = lists().findIndex(function (list) {
      return list.id === saved;
    });
    showTab(Math.max(at, 0));
    document.body.addEventListener("htmx:afterSwap", markTabs);
    document.addEventListener("click", function (e) {
      const tab = e.target.closest(".tab[data-tab]");
      if (!tab) return;
      const at = lists().findIndex(function (list) {
        return list.id === tab.dataset.tab;
      });
      if (at < 0) return;
      setTab(at);
      // A click leaves focus on the page, so Enter opens the selected row.
      if (e.detail !== 0) tab.blur();
    });
    // So does a click on the tab line's window note, as on the toolbar.
    document.addEventListener("click", function (e) {
      const note = e.detail !== 0 && e.target.closest(".wmenu > summary");
      if (note) setTimeout(function () { note.blur(); });
    });
  }
  // The index's filter, its URL's query, remembered for this tab: links
  // to the bare index go back to it filtered as you left it, while a bare
  // `/` you type or load stays unfiltered. An empty filter forgets it.
  // A tab opened from another, as a PR opened in a new tab is, starts
  // with no session storage, so it takes the latest filter any tab kept;
  // a tab that left its index unfiltered keeps "" so it doesn't.
  const FILTER_KEY = "sanic-review.filter";
  function lastFilter() {
    let own;
    try {
      own = window.sessionStorage.getItem(FILTER_KEY);
    } catch (err) {
      return "";
    }
    if (own !== null) return own;
    const latest = remembered(FILTER_KEY) || "";
    try {
      window.sessionStorage.setItem(FILTER_KEY, latest);
    } catch (err) {
      // Not kept; the next look takes the latest again.
    }
    return latest;
  }
  // The panes' every reread replaces the URL too, so only a filter this
  // tab changed becomes the latest: an index left open elsewhere doesn't
  // keep putting its own back. A new tab's unfiltered index changed
  // nothing, so another tab's filter stays the latest.
  function keepFilter(query) {
    let changed = false;
    try {
      const own = window.sessionStorage.getItem(FILTER_KEY);
      changed = own === null ? query !== "" : own !== query;
      window.sessionStorage.setItem(FILTER_KEY, query);
    } catch (err) {
      // Storage may be off; the links stay bare.
    }
    if (changed) remember(FILTER_KEY, query);
    homeLinks(document);
  }
  function indexHref() {
    const query = lastFilter();
    return query ? "/?" + query : "/";
  }
  // Off the index, every link to a bare `/` is a way back to it; on it, a
  // bare `/` is also where a control such as `clear` or hiding archived
  // PRs goes, so only the top bar's is. Marked, since a rewritten link no
  // longer matches `href="/"` and the index's filter can change again.
  // A `data-list` link is the way back to the list instead: see listLink.
  const INDEX_LINKS =
    page === "index" ? "header.topbar a.home" : 'a[href="/"]:not([data-list]), a[data-index]';
  // The list this tab last showed, for a posted review's way back: the
  // index or a group's page. Only those pages record it, so a PR page or
  // a group that 404s leaves the last one standing.
  const BACK_KEY = "sanic-review.back";
  function keepList() {
    let list;
    if (page === "index") list = "/";
    else if (page === "label") list = window.location.pathname;
    else return;
    try {
      window.sessionStorage.setItem(BACK_KEY, list);
    } catch (err) {
      // Storage may be off; the way back is the index.
    }
  }
  // The stored path becomes an `href`, so only a group's page passes.
  function listLink() {
    try {
      const list = window.sessionStorage.getItem(BACK_KEY);
      if (list !== null && /^\/groups\/[0-9]+$/.test(list)) {
        return { href: list, label: "Back to the group" };
      }
    } catch (err) {
      // Storage may be off.
    }
    return { href: indexHref(), label: "Back to PR List" };
  }
  function homeLinks(root) {
    const href = indexHref();
    root.querySelectorAll(INDEX_LINKS).forEach(function (link) {
      link.dataset.index = "";
      link.setAttribute("href", href);
    });
    const list = listLink();
    root.querySelectorAll("a[data-list]").forEach(function (link) {
      link.setAttribute("href", list.href);
      // The label is the leading text; the Esc keycap after it stays.
      if (link.firstChild && link.firstChild.nodeType === Node.TEXT_NODE) {
        link.firstChild.nodeValue = list.label;
      }
    });
  }
  // The index's filter as the server spells it: a URL loaded as typed,
  // such as `/?q=`, may not be, while the panes reread with the server's.
  function shownFilter() {
    const panes = document.getElementById("panes");
    const href = panes && panes.getAttribute("hx-get");
    return href ? href.replace(/^\/\??/, "") : window.location.search.slice(1);
  }
  function recall() {
    keepList();
    if (page === "index") keepFilter(shownFilter());
    else homeLinks(document);
  }
  // A review that went whole leaves its result's page for the list, which
  // says so instead, and selects the next PR that needs you. Its page has no
  // mark if there's anything else to it, and stays.
  const POSTED_KEY = "sanic-review.posted";
  function leavePosted() {
    const posted = document.getElementById("posted");
    if (!posted) return;
    const { key, says, review } = posted.dataset;
    try {
      window.sessionStorage.setItem(POSTED_KEY, JSON.stringify({ key, says, review, at: Date.now() }));
    } catch (err) {
      // The list couldn't say it, so this page does.
      return;
    }
    window.location.replace(listLink().href);
  }
  function takePosted() {
    try {
      const posted = JSON.parse(window.sessionStorage.getItem(POSTED_KEY));
      window.sessionStorage.removeItem(POSTED_KEY);
      // One the list never came up to say is old news later.
      return posted && Date.now() - posted.at < 60000 ? posted : null;
    } catch (err) {
      return null;
    }
  }
  // The list's rows as you left them: a PR you've posted to since may have
  // left it, or be further down, and the next is the one that was after it.
  const ORDER_KEY = "sanic-review.order";
  const allRows = () => Array.from(lists()[focus] ? lists()[focus].querySelectorAll("[data-row]") : []);
  function keepOrder() {
    try {
      window.sessionStorage.setItem(ORDER_KEY, JSON.stringify(allRows().map(idOf)));
    } catch (err) {
      // Then the next is the list's first.
    }
  }
  function orderWas() {
    try {
      return JSON.parse(window.sessionStorage.getItem(ORDER_KEY)) || [];
    } catch (err) {
      return [];
    }
  }
  function selectAfter(key) {
    const needs = allRows().filter(function (row) {
      return !row.matches("[data-group]") && idOf(row) !== key && row.querySelector(".goldring");
    });
    const was = orderWas();
    const order = was.includes(key) ? was : allRows().map(idOf);
    const after = order.slice(order.indexOf(key) + 1).find((id) => needs.some((row) => idOf(row) === id));
    const next = needs.find((row) => idOf(row) === after) || needs[0];
    if (!next) return;
    // Folded away, it couldn't be selected.
    for (let fold = next.closest("details, .lgroup"); fold; fold = fold.parentElement.closest("details, .lgroup")) {
      if (isOpen(fold)) continue;
      setOpen(fold, true);
      if (fold.id) peeked.add(fold.id);
    }
    selected[focus] = idOf(next);
    draw(true);
  }
  function sayPosted() {
    const posted = takePosted();
    if (!posted) return;
    selectAfter(posted.key);
    say(posted.says, true);
    if (!/^https:\/\//.test(posted.review)) return;
    const link = document.createElement("a");
    link.href = posted.review;
    link.target = "_blank";
    link.rel = "noopener noreferrer";
    link.textContent = "Open on GitHub ↗";
    notice.append(" · ", link);
  }
  // A bare `/` reached from another page shows the last filter again; Back,
  // reload and moves within the index don't, or they'd undo a clear.
  function restoreFilter() {
    const nav = window.performance.getEntriesByType("navigation")[0];
    if (!nav || nav.type !== "navigate") return false;
    try {
      const ref = new URL(document.referrer);
      if (ref.origin === window.location.origin && ref.pathname === "/") return false;
    } catch (err) {
      // No referrer: typed, or a bookmark.
    }
    const query = lastFilter();
    if (!query) return false;
    try {
      // The index keeps it again; a query it refuses mustn't trap the tab.
      window.sessionStorage.setItem(FILTER_KEY, "");
    } catch (err) {
      // Then nothing was kept to trap it either.
    }
    window.location.replace("/?" + query);
    return true;
  }
  if (page === "index" && !window.location.search && restoreFilter()) return;
  recall();
  leavePosted();
  // The toolbar, its clear links and the refresh all put the filter in
  // the URL this way, as the server spells it. The panes aren't swapped
  // in yet.
  if (page === "index") {
    document.body.addEventListener("htmx:replacedInHistory", function () {
      keepFilter(window.location.search.slice(1));
    });
  }
  // A page Back brings back as it was has the links, and on the index the
  // URL, of when you left it; the filter may have changed since.
  window.addEventListener("pageshow", function (e) {
    if (e.persisted) recall();
  });
  document.body.addEventListener("htmx:historyRestore", recall);
  // On the index nothing swapped in links to it, and the top bar stays.
  if (page !== "index") {
    document.body.addEventListener("htmx:afterSwap", function (e) {
      homeLinks(e.detail.target.isConnected ? e.detail.target : document);
    });
  }
  // The files view's layout, remembered the same way.
  const LAYOUT_KEY = "sanic-review.layout";
  // Goes to the remembered view when this page has both and the URL names
  // none; a fresh load and a results swap both end here.
  function goRemembered() {
    const params = new URLSearchParams(window.location.search);
    const want = new URLSearchParams(params);
    // Only a page with drafts in both views has a view to pick; any page
    // with the files view takes its layout.
    const picks = document.querySelector("#views[data-remember]");
    if (picks && !params.has("view") && remembered(VIEW_KEY) === "files") want.set("view", "files");
    if (want.get("view") === "files" && !params.has("layout") && remembered(LAYOUT_KEY) === "split") {
      want.set("layout", "split");
    }
    if (document.getElementById("views") && want.toString() !== params.toString()) {
      window.location.replace(window.location.pathname + "?" + want.toString() + window.location.hash);
    }
  }
  if (page === "pr") {
    goRemembered();
    document.addEventListener("click", function (e) {
      const tab = e.target.closest("#views[data-remember] a[data-view]");
      if (tab) remember(VIEW_KEY, tab.dataset.view);
      const layout = e.target.closest("#layouts a[data-layout]");
      if (layout) remember(LAYOUT_KEY, layout.dataset.layout);
    });
  }

  // The files view's files: each folds, and ticking one viewed folds it
  // and keeps it folded next time, for this PR at this head.
  // Run again after a swap that replaces `main`, which brings a new element.
  const filesBound = new WeakSet();
  function setupFiles() {
    const files = page === "pr" && document.querySelector("#drafts.files");
    if (!files || filesBound.has(files)) return;
    filesBound.add(files);
    const viewedKey = "sanic-review.viewed:" + files.dataset.viewed;
    const viewed = new Set();
    try {
      JSON.parse(remembered(viewedKey) || "[]").forEach(function (path) {
        viewed.add(path);
      });
    } catch (err) {
      // Something else wrote it; start over.
    }
    const fold = function (file, folded) {
      file.classList.toggle("folded", folded);
      const button = file.querySelector(".fold");
      if (button) button.setAttribute("aria-expanded", String(!folded));
    };
    const treeLink = function (file) {
      return files.querySelector('.tree a[href="#' + file.id + '"]');
    };
    files.querySelectorAll(".file").forEach(function (file) {
      const done = viewed.has(file.dataset.path);
      const box = file.querySelector(".viewed input");
      if (box) box.checked = done;
      const link = treeLink(file);
      if (link) link.classList.toggle("done", done);
      if (done) fold(file, true);
    });
    files.addEventListener("click", function (e) {
      const button = e.target.closest(".file .fold");
      if (button) {
        const file = button.closest(".file");
        fold(file, !file.classList.contains("folded"));
        draw(false);
        return;
      }
      // Jumping to a folded file unfolds it.
      const link = e.target.closest(".tree a[href^='#']");
      const target = link && document.getElementById(link.getAttribute("href").slice(1));
      if (target) fold(target, false);
    });
    files.addEventListener("change", function (e) {
      const box = e.target.closest(".file .viewed input");
      if (!box) return;
      const file = box.closest(".file");
      if (box.checked) viewed.add(file.dataset.path);
      else viewed.delete(file.dataset.path);
      remember(viewedKey, JSON.stringify(Array.from(viewed)));
      const link = treeLink(file);
      if (link) link.classList.toggle("done", box.checked);
      fold(file, box.checked);
      draw(false);
    });
    // On a narrow window the file list starts folded, above the files.
    const tree = files.querySelector(".tree");
    if (tree && window.matchMedia("(max-width: 1000px)").matches) tree.open = false;
  }
  setupFiles();
  document.body.addEventListener("htmx:afterSettle", setupFiles);

  // A click in the filter's toolbar sends it and leaves the keys with the
  // lists: nothing there keeps focus but the text box. A key's click, such
  // as Space on a box you tabbed to, has no detail, and keeps it.
  const filterForm = document.getElementById("filter");
  if (filterForm) {
    filterForm.addEventListener("click", function (e) {
      if (e.detail === 0 || e.target.closest("#fq")) return;
      setTimeout(function () {
        const active = document.activeElement;
        if (active && filterForm.contains(active) && active.id !== "fq") active.blur();
      });
    });
  }
  // Clearing the filter in place keeps the selection, as ticking does. A
  // chip's × or the All segment clears just its facet's picks, or the words.
  document.addEventListener("click", function (e) {
    const clear = e.target.closest("a.fclear");
    if (!clear || !filterForm || e.button !== 0 || e.ctrlKey || e.metaKey || e.shiftKey) return;
    e.preventDefault();
    const facet = clear.dataset.facet;
    const words = !facet || facet === "q";
    if (!facet || facet !== "q") {
      const boxes = facet
        ? filterForm.querySelectorAll('input[type=checkbox][name="' + facet + '"]')
        : filterForm.querySelectorAll("input[type=checkbox]");
      boxes.forEach(function (box) {
        box.checked = false;
      });
    }
    // Words are emptied as typing would, so htmx's `changed` knows the box
    // is empty and the same words typed again are sent.
    const box = document.getElementById("fq");
    if (words && box.value) {
      box.value = "";
      htmx.trigger(box, "input");
    } else {
      htmx.trigger(filterForm, "change");
    }
  });

  // Filters the lists in place to what needs you, or back to every status
  // once they are. The boxes are the filter's own, so it's sent and shown as
  // a tick of Needs you is.
  const statusBoxes = () => Array.from(filterForm.querySelectorAll('input[type=checkbox][name="status"]'));
  const onlyNeeds = (boxes) => boxes.every((box) => box.checked === (box.value === "needs-you"));
  function filterToNeeds() {
    if (!filterForm) return;
    const boxes = statusBoxes();
    const needs = boxes.find((box) => box.value === "needs-you");
    if (!needs) {
      say("No PR needs you");
      return;
    }
    const on = onlyNeeds(boxes);
    boxes.forEach(function (box) {
      box.checked = box === needs && !on;
    });
    htmx.trigger(filterForm, "change");
  }
  // A tab's gold chip, how many of its PRs need you, picks the tab and filters
  // to them, or with that filter on already, only the open tab's takes it off.
  // A click leaves the keys with the lists, as on the tab.
  document.addEventListener("click", function (e) {
    const chip = e.target.closest("a[data-needs]");
    if (!chip || !filterForm || e.button !== 0 || e.ctrlKey || e.metaKey || e.shiftKey) return;
    e.preventDefault();
    if (e.detail !== 0) chip.blur();
    const switches = chip.dataset.needs !== document.documentElement.dataset.tab;
    setTab(lists().findIndex((list) => list.id === chip.dataset.needs));
    if (!switches || !onlyNeeds(statusBoxes())) filterToNeeds();
  });

  // A facet's all/none ticks its boxes in place, folded ones and the other
  // tab's too.
  document.addEventListener("click", function (e) {
    const toggle = e.target.closest("a.fall");
    if (!toggle || !filterForm || e.button !== 0 || e.ctrlKey || e.metaKey || e.shiftKey) return;
    e.preventDefault();
    const tick = toggle.dataset.tick === "true";
    toggle.closest(".fdd-panel").querySelectorAll("input[type=checkbox]").forEach(function (box) {
      box.checked = tick;
    });
    htmx.trigger(filterForm, "change");
  });

  // One dropdown or the window chip is open at a time; a click outside it
  // closes it.
  document.addEventListener(
    "toggle",
    function (e) {
      const opened = e.target;
      if (!(opened instanceof HTMLDetailsElement) || !opened.open || !opened.matches(dropdown())) return;
      document.querySelectorAll(dropdown()).forEach(function (other) {
        if (other !== opened) other.open = false;
      });
    },
    true
  );
  document.addEventListener("click", function (e) {
    document.querySelectorAll(dropdown()).forEach(function (dd) {
      if (dd.open && !dd.contains(e.target)) dd.open = false;
    });
  });

  // Your review's list of drafts goes to one, which the keys then act on.
  document.addEventListener("click", function (e) {
    const link = e.button === 0 && e.target.closest("[data-outline] > a");
    if (!link || e.ctrlKey || e.metaKey || e.shiftKey) return;
    // From the preview, back to the drafts, at that one.
    closePreview();
    selected[focus] = "draft-" + link.parentElement.dataset.outline;
    draw(false);
  });

  const STATUSES = ["pending", "accepted", "rejected", "dismissed", "posted"];
  function retally() {
    document.querySelectorAll("#review-bar [data-count]").forEach(function (b) {
      b.textContent = document.querySelectorAll("#drafts .draft." + b.dataset.count).length;
    });
    document.querySelectorAll("#drafts [data-ccount]").forEach(function (b) {
      b.textContent = document.querySelectorAll(
        "#drafts .draft:not(.summary)." + b.dataset.ccount,
      ).length;
    });
    drawReview();
    // How far through the drafts you are: decided is all but the pending.
    const bar = document.getElementById("review-bar");
    if (!bar) return;
    const count = function (status) {
      return document.querySelectorAll("#drafts .draft." + status).length;
    };
    bar.querySelectorAll("[data-outline]").forEach(function (item) {
      const draft = document.getElementById("draft-" + item.dataset.outline);
      const status = draft && STATUSES.find((status) => draft.classList.contains(status));
      if (!status) return;
      item.className = status;
      item.querySelector(".mk > .vh").textContent = status;
    });
    const total = document.querySelectorAll("#drafts .draft").length;
    const pending = count("pending");
    const accepted = count("accepted");
    const rejected = count("rejected");
    const dismissed = count("dismissed");
    const shown = { decided: total - pending, total: total, left: pending };
    bar.querySelectorAll("[data-prog]").forEach(function (el) {
      el.textContent = shown[el.dataset.prog];
    });
    const progress = bar.querySelector(".progress");
    if (!progress) return;
    const pct = function (n) {
      return total ? (n * 100) / total : 0;
    };
    const good = pct(accepted + count("posted"));
    const acc = progress.querySelector("rect.acc");
    const rej = progress.querySelector("rect.rej");
    if (acc) acc.setAttribute("width", good.toFixed(2) + "%");
    if (rej) {
      rej.setAttribute("x", good.toFixed(2) + "%");
      rej.setAttribute("width", pct(rejected + dismissed).toFixed(2) + "%");
    }
    progress.setAttribute(
      "aria-label",
      accepted + " accepted, " + rejected + " rejected, " + pending + " pending" +
        (dismissed ? ", " + dismissed + " dismissed" : ""),
    );
  }

  // Posting a review is two steps on one button of Your review, which stays
  // where it is: the first accepts what's left and shows the preview in the
  // drafts' place, the second posts what that preview shows. The preview is
  // the server's own page, asked for as the form would ask, and its form is
  // what's sent, so this decides nothing about what a post may do.
  //
  // `ask` counts the previews asked for, so only the last one's answer
  // shows; `loading` is while one is on its way; `at` is when the button last
  // took on another job, before which a press was meant for the one it had;
  // `from` is where to go back to in the drafts.
  const preview = { ask: 0, loading: false, at: page === "confirm" ? Date.now() : 0, from: null };
  function reviewBar() {
    return page === "pr" ? document.getElementById("review-bar") : null;
  }
  function previewPart() {
    return document.getElementById("pv");
  }
  // What Accept all would accept: not a draft the agent flags obsolete.
  function acceptable() {
    return Array.from(document.querySelectorAll("#drafts .draft.pending")).filter(function (draft) {
      return !draft.querySelector(".obsolete.flagged");
    });
  }
  // The preview's form, while it may be sent.
  function readyToPost() {
    const form = document.querySelector("#pv #confirm");
    const button = form && form.querySelector("button[type=submit]");
    return !preview.loading && button && !button.disabled ? form : null;
  }
  function drawReview() {
    const bar = reviewBar();
    if (!bar) return;
    const open = Boolean(previewPart());
    const sent = Boolean(document.querySelector("#pv #confirm[data-sent]"));
    const n = acceptable().length;
    const accepted = document.querySelectorAll("#drafts .draft.accepted").length;
    const all = document.getElementById("accept-all");
    all.querySelector("[data-accept-count]").textContent = n;
    all.classList.toggle("gone", n === 0 || open);
    const go = document.getElementById("preview");
    const picked = bar.querySelector('input[name="event"]:checked');
    go.querySelector(".w").textContent = open
      ? picked.dataset.post
      : n > 0
        ? "Accept " + n + " and preview"
        : "Preview";
    go.disabled = open ? !readyToPost() : preview.loading;
    const other = document.getElementById("preview-only");
    other.querySelector(".w").textContent = open ? "Back to the drafts" : "Preview only the " + accepted + " accepted";
    other.querySelector(".k").textContent = open ? "Esc" : "p";
    other.classList.toggle("gone", !open && (n === 0 || accepted === 0));
    other.disabled = sent;
    bar.querySelector("fieldset.verdict").disabled = sent;
    const fine = bar.querySelector(".nopost");
    if (!fine) return;
    if (!fine.dataset.first) fine.dataset.first = fine.textContent;
    fine.textContent = open ? fine.dataset.sentOnce : fine.dataset.first;
  }

  // A card that waited for the comments it's about can be sent once they've
  // loaded: a new job for its button, on its own page too. One that still
  // waits holds up no key.
  document.body.addEventListener("htmx:afterSwap", function (e) {
    if (!e.detail.target.matches("#submitpreview, #revisecard")) return;
    const button = document.querySelector("#" + e.detail.target.id + " #confirm button[type=submit]");
    if (button && !button.disabled) preview.at = shown = Date.now();
    drawReview();
  });

  // The verdict you picked yourself, and the run it's for. Accept all brings
  // the page back with the agent's picked, which yours outlasts.
  let ownVerdict = null;
  function keepVerdict(radio) {
    ownVerdict = { action: radio.form.getAttribute("action"), value: radio.value };
  }
  function pickVerdict(n) {
    const bar = reviewBar();
    const radio = bar && bar.querySelectorAll('input[name="event"]')[n - 1];
    if (radio) radio.click();
    return Boolean(radio);
  }
  // A click, not a change: picking the one that's already on is a pick too.
  document.addEventListener("click", function (e) {
    if (e.target.matches('#review-bar input[name="event"]')) keepVerdict(e.target);
  });
  document.addEventListener("change", function (e) {
    if (!e.target.matches('#review-bar input[name="event"]')) return;
    // One still loading is asked for again as it comes, if it has to be.
    if (previewPart()) previewAgain();
  });
  // One the browser put back, going back to the page, was yours.
  window.addEventListener("pageshow", function (e) {
    const bar = reviewBar();
    const radio = bar && bar.querySelector('input[name="event"]:checked');
    if (radio && !radio.defaultChecked) keepVerdict(radio);
    if (e.persisted && bar) closePreview(true);
  });
  document.body.addEventListener("htmx:afterSwap", function () {
    const bar = ownVerdict && reviewBar();
    if (!bar || bar.getAttribute("action") !== ownVerdict.action) return;
    bar.querySelector('input[name="event"][value="' + ownVerdict.value + '"]').checked = true;
  });

  // Whether text of yours isn't saved, so nothing may be previewed over it.
  function textLeft() {
    const clash = document.querySelector("#drafts .dc.clash");
    if (clash) {
      clash.scrollIntoView({ block: "nearest" });
      say("First choose which text the draft changed elsewhere keeps");
      return true;
    }
    // A save that failed has said so.
    return Array.from(document.querySelectorAll("#drafts .edit textarea")).some(unsaved);
  }
  // The first step. With `accept`, by Accept all's own form, so that it takes
  // what that would, and keeps its Undo for when you go back.
  function startPreview(accept) {
    if (preview.loading || previewPart()) return;
    const ask = ++preview.ask;
    const run = runToPost();
    preview.loading = true;
    drawReview();
    const load = function () {
      if (ask !== preview.ask || otherRun(run)) return;
      // Whatever kept them from being accepted has been said.
      if (textLeft() || (accept && acceptable().length > 0)) closePreview();
      else previewAgain();
    };
    document.querySelectorAll("#drafts .dc").forEach(saveFirst);
    whenAnswered(function () {
      if (ask !== preview.ask || otherRun(run)) return;
      if (accept && acceptable().length > 0 && !textLeft()) {
        document.getElementById("accept-all-form").requestSubmit();
        whenAnswered(load);
      } else load();
    });
  }
  // The run Your review is of, as its form says.
  function runToPost() {
    const bar = reviewBar();
    return bar && bar.getAttribute("action");
  }
  // Whether the page has come to show another run than `run` since, whose
  // drafts you haven't seen: then the preview is off, and it says so.
  function otherRun(run) {
    if (runToPost() === run) return false;
    closePreview();
    say("The page shows other drafts now, so nothing was previewed", true);
    return true;
  }
  // The preview of the verdict as it's picked now.
  function previewAgain() {
    const bar = reviewBar();
    askPreview(bar.getAttribute("action"), new FormData(bar));
  }
  // Posts `data` for the preview, or gets it from `url`. Until it's here
  // there's no form to send: the one for the last verdict goes at once.
  function askPreview(url, data) {
    const ask = ++preview.ask;
    const run = runToPost();
    const asked = asks;
    const event = data ? data.get("event") : new URL(url, window.location.href).searchParams.get("event");
    preview.loading = true;
    const part = previewPart();
    if (part) {
      part.classList.add("stale");
      const form = part.querySelector("#confirm");
      if (form) form.remove();
    }
    drawReview();
    fetch(url, { credentials: "same-origin", method: data ? "POST" : "GET", body: data && new URLSearchParams(data) })
      .then(function (resp) {
        // An edit or a decision still on its way may not go through.
        return resp
          .text()
          .then((text) => new Promise((done) => whenAnswered(() => done(text))))
          .then(function (text) {
            if (ask !== preview.ask || otherRun(run)) return;
            // You've edited a draft meanwhile, and it isn't saved, which has
            // been said: the preview is of its old text.
            if (textLeft()) {
              closePreview();
              return;
            }
            // Or something was saved or decided, or another verdict picked.
            if (reviewBar().querySelector('input[name="event"]:checked').value !== event) {
              previewAgain();
              return;
            }
            if (asks !== asked) {
              askPreview(url, data);
              return;
            }
            const answer = new DOMParser().parseFromString(text, "text/html");
            const fresh = resp.ok && answer.getElementById("submitpreview");
            if (fresh) {
              preview.loading = false;
              showPreview(fresh);
              return;
            }
            // Nothing to post, or a question first.
            closePreview();
            const card = answer.querySelector(".cf");
            if (card) showCard(card);
            else say(trouble(resp, answer), true);
          });
      })
      .catch(function (err) {
        if (ask !== preview.ask) return;
        closePreview();
        say("The preview didn't load (" + err.message + "); try again", true);
      });
  }
  function showPreview(fresh) {
    const main = document.querySelector("main");
    const bar = reviewBar();
    let part = previewPart();
    const opens = !part;
    if (opens) {
      const field = document.activeElement;
      // You've gone on to write something meanwhile.
      if (field && main.contains(field) && inTextField(field)) {
        closePreview();
        return;
      }
      preview.from = { y: window.scrollY, selected: selected[focus], comment: comment };
      part = document.createElement("div");
      part.id = "pv";
      const drafts = main.querySelector(".prmain");
      if (drafts) part.className = "prmain";
      (drafts || bar).after(part);
      main.classList.add("previewing");
    }
    part.classList.remove("stale");
    part.replaceChildren(document.importNode(fresh, true));
    htmx.process(part);
    localTimes(part);
    if (opens) {
      // To its start, unless that's further down, and no further than keeps
      // your review where it's stuck.
      const beside = wide.matches && part.closest(".prcols");
      const top = beside
        ? beside.getBoundingClientRect().top - parseFloat(getComputedStyle(bar.closest(".prside")).top)
        : part.getBoundingClientRect().top - (bar.closest(".sidesec") || bar).offsetHeight;
      window.scrollTo(window.scrollX, Math.min(preview.from.y, top + window.scrollY));
    }
    drawReview();
    preview.at = shown = Date.now();
  }
  // Back to the drafts, as they were but for what's been accepted; or, on
  // its way, never mind. Not once it's being posted, unless `anyway`.
  function closePreview(anyway) {
    const part = previewPart();
    if (part && !anyway && part.querySelector("#confirm[data-sent]")) return;
    preview.ask += 1;
    preview.loading = false;
    if (part) {
      part.remove();
      document.querySelector("main").classList.remove("previewing");
      selected[focus] = preview.from.selected;
      comment = preview.from.comment;
      draw(false);
      window.scrollTo(window.scrollX, preview.from.y);
      preview.at = shown = Date.now();
    }
    drawReview();
  }
  // The second step.
  function postPreview() {
    const form = readyToPost();
    if (form) form.requestSubmit();
  }
  document.addEventListener("submit", function (e) {
    if (e.target.id !== "review-bar") return;
    e.preventDefault();
    // The second click of a double click was meant for what the button was.
    if (Date.now() - preview.at < SETTLE_MS) return;
    const first = !e.submitter || e.submitter.id === "preview";
    if (!previewPart()) startPreview(first);
    else if (first) postPreview();
    else closePreview();
  });
  // Every post of a review comes by here, whatever pressed for it: once, on
  // a preview that's been in view a moment, that's of the verdict picked.
  function sendReview(e) {
    const form = e.target;
    if (!form.matches("#submitpreview #confirm")) return;
    const picked = reviewBar() && reviewBar().querySelector('input[name="event"]:checked');
    const waits = form.querySelector("button[type=submit]:disabled");
    if (
      preview.loading ||
      waits ||
      Date.now() - preview.at < SETTLE_MS ||
      (picked && picked.value !== form.elements.event.value) ||
      spend(form)
    ) {
      e.preventDefault();
    }
    drawReview();
  }
  document.addEventListener("submit", sendReview);
  // The preview's links to the drafts it's of go back to them.
  document.addEventListener("click", function (e) {
    const link = e.button === 0 && e.target.closest("#pv a[href]");
    if (!link || link.pathname !== window.location.pathname || link.host !== window.location.host) return;
    if (e.ctrlKey || e.metaKey || e.shiftKey || e.altKey) return;
    e.preventDefault();
    closePreview();
    const draft = document.getElementById(link.hash.slice(1));
    if (!draft || !draft.matches(".draft")) return;
    selected[focus] = draft.id;
    draw(true);
  });

  // The run list is folded, over the files in a fold of its own; a page
  // opened at #runs opens it.
  if (page === "pr" && window.location.hash === "#runs") {
    const runs = document.getElementById("runs");
    for (let fold = runs; fold; fold = fold.parentElement.closest("details")) fold.open = true;
    if (runs) runs.scrollIntoView();
  }

  // A run's output, followed live: stay at the bottom while you were
  // there, and leave the view alone once you've scrolled up to read.
  const output = document.getElementById("output");
  if (output) {
    const NEAR = 80;
    const atEnd = function () {
      return window.innerHeight + window.scrollY >= document.documentElement.scrollHeight - NEAR;
    };
    let following = false;
    document.body.addEventListener("htmx:beforeSwap", function (e) {
      if (output.contains(e.detail.target)) following = atEnd();
    });
    document.body.addEventListener("htmx:afterSwap", function () {
      if (following) window.scrollTo(0, document.documentElement.scrollHeight);
      following = false;
    });
  }

  // A run log box follows its newest line while it was within a few pixels
  // of the bottom before a swap, and stays put once you've scrolled up.
  const BOX_NEAR = 24;
  const pinned = new Set();
  document.body.addEventListener("htmx:beforeSwap", function (e) {
    const target = e.detail.target;
    const box = target && target.closest ? target.closest("[data-follow-box]") : null;
    if (box && box.scrollTop + box.clientHeight >= box.scrollHeight - BOX_NEAR) pinned.add(box);
  });
  document.body.addEventListener("htmx:afterSwap", function () {
    pinned.forEach(function (box) {
      box.scrollTop = box.scrollHeight;
    });
    pinned.clear();
  });

  // The PR page's open run log marks the end of its run (the server only
  // does for a box it's polling for): swap `main` for what a load shows now.
  let flipping = false;
  function showResults(words) {
    if (flipping) return;
    flipping = true;
    const main = document.querySelector("main");
    const drafts = document.getElementById("drafts");
    const was = drafts ? drafts.getBoundingClientRect().top : 0;
    const done = function () {
      flipping = false;
    };
    htmx
      .ajax("GET", window.location.pathname + window.location.search, {
        target: "main",
        select: "main",
        selectOOB: "#counts",
        swap: "outerHTML",
      })
      .then(function () {
        // The promise settles on an error status too, which swaps nothing and
        // leaves the responseError notice to say so.
        if (main.isConnected) return done();
        const now = document.getElementById("drafts");
        if (now && drafts) window.scrollBy(0, now.getBoundingClientRect().top - was);
        say(words);
        goRemembered();
        done();
      }, done);
  }
  document.body.addEventListener("htmx:sendError", function () {
    if (flipping) say("The results didn't load: the server didn't answer. Reload the page to see them.");
  });
  // Whether redrawing `main` would interrupt you: you're in one of its fields,
  // or left text in one that's not saved, or have a preview, or one coming.
  function midEdit(main) {
    const field = document.activeElement;
    return preview.loading || Boolean(previewPart()) || (field && main.contains(field) && inTextField(field)) || hasUnsavedText(main);
  }

  // Going back to a PR's page, the browser shows it as it first loaded, or
  // kept whole as you left it: either may be older than your last decisions,
  // or than what happened elsewhere since. So its drafts are asked for again,
  // and those that differ are redrawn, or `main` if they're other drafts or
  // some have been posted.
  function boxesOf(card) {
    return Array.from(card.querySelectorAll("form[action] textarea[name]"));
  }
  const unsaved = (box) => box.value !== box.defaultValue;
  // A card as the server wrote it, but for what the script or time changes.
  function asServed(card) {
    const copy = card.cloneNode(true);
    // When this load asked for the PR's comments.
    copy.querySelectorAll('input[name="since"]').forEach((field) => field.remove());
    [copy].concat(Array.from(copy.querySelectorAll("*"))).forEach(function (el) {
      el.classList.remove("selected", "editing", "clash", "expanded", "reflow", "swallowed", "hov");
      if (el.classList.length === 0) el.removeAttribute("class");
      ["style", "open", "data-min-height", "data-put-back", "data-now"].forEach(function (name) {
        el.removeAttribute(name);
      });
      if (el.matches("time")) {
        el.removeAttribute("title");
        el.textContent = "";
      }
    });
    return copy;
  }
  // Opens `box`, which holds text you haven't saved, and says so. Leaving it
  // saves a draft's own, as ever. `unfocused` as for `editDraft`.
  function reopenBox(box, unfocused) {
    const revise = box.closest("details.revise");
    if (revise) {
      // An accepted draft collapsed to one line would hide it.
      box.closest(".dc").classList.add("expanded");
      revise.open = true;
      return;
    }
    if (unsaved(box)) box.dataset.putBack = "true";
    const y = window.scrollY;
    editDraft(box.closest(".dc"), unfocused);
    window.scrollTo(window.scrollX, y);
  }
  // Brings `card` up to `fresh`, keeping what's typed in it. Whether it
  // could: a draft with no box left for the text stays as it was.
  function bringUp(card, fresh) {
    const typed = boxesOf(card).filter(unsaved);
    const showTyped = function () {
      typed.forEach(function (box) {
        const shown = box.closest(".edit") ? card.classList.contains("editing") : box.closest("details").open;
        if (!shown) reopenBox(box);
      });
    };
    if (asServed(card).isEqualNode(asServed(fresh))) {
      showTyped();
      return true;
    }
    const kept = typedIn(card, fresh);
    if (kept.some((k) => k.lost)) {
      showTyped();
      return false;
    }
    const id = card.id;
    const expanded = card.classList.contains("expanded");
    swapWhole(card, fresh.outerHTML);
    const now = document.getElementById(id);
    if (expanded) now.classList.add("expanded");
    putTyped(kept, now);
    return true;
  }
  // The boxes of `root` that you've typed in, or are in, each with where it
  // is among those of `fresh`, which is to take `root`'s place; `lost` if
  // it's not there to take the text.
  function typedIn(root, fresh) {
    const boxes = boxesOf(fresh);
    return boxesOf(root)
      .filter((box) => unsaved(box) || box === document.activeElement)
      .map(function (box) {
        const at = boxes.findIndex(function (b) {
          return b.name === box.name && b.form.getAttribute("action") === box.form.getAttribute("action");
        });
        const was = box.form.elements.was;
        return {
          at: at,
          lost: at < 0 && unsaved(box),
          text: box.value,
          unsaved: unsaved(box),
          was: was && was.value,
          caret: box === document.activeElement && [box.selectionStart, box.selectionEnd, box.selectionDirection],
        };
      });
  }
  // Puts `kept` back in `now`'s boxes.
  function putTyped(kept, now, unfocused) {
    const boxes = boxesOf(now);
    kept.forEach(function (k) {
      const box = boxes[k.at];
      if (!box) return;
      const typed = k.unsaved && box.value !== k.text;
      if (!typed && !k.caret) return;
      if (typed) {
        box.value = k.text;
        const was = box.form.elements.was;
        if (was && was.value !== k.was) {
          // Typed over text the draft no longer has. `was` stays what it was
          // typed over, which the server refuses, until you choose.
          box.form.dataset.now = was.value;
          was.value = k.was;
          box.closest(".dc").classList.add("clash");
        }
      }
      reopenBox(box, unfocused);
      if (k.caret) {
        box.focus({ preventScroll: true });
        box.setSelectionRange(...k.caret);
      }
    });
  }
  // What's typed in `target`, for `putTyped` once `content`, an answer's page
  // or card, takes its place. Null, and it says so, if some has no box there.
  function carryTyped(target, content) {
    const fresh = new DOMParser().parseFromString(content, "text/html").querySelector(target.matches("main") ? "main" : ".dc");
    const kept = fresh ? typedIn(target, fresh) : [];
    if (kept.some((k) => k.lost)) {
      say(COPY_FIRST, true);
      return null;
    }
    return kept;
  }
  const COPY_FIRST = "These drafts have changed: copy what you typed, then reload the page to see them";
  function draftsAgain(restored) {
    const main = document.querySelector("main");
    const drafts = document.getElementById("drafts");
    if (!drafts) return;
    // One you act on meanwhile is as its own answer says. By id, as that
    // answer brings another card.
    const acted = new Set();
    const act = (e) => acted.add(e.detail.target.id);
    document.body.addEventListener("htmx:beforeRequest", act);
    fetch(window.location.pathname + window.location.search, { cache: "reload", credentials: "same-origin" })
      .then(function (resp) {
        if (!resp.ok) throw new Error("status " + resp.status);
        return resp.text();
      })
      .then(function (text) {
        if (!main.isConnected || flipping) return;
        const served = new DOMParser().parseFromString(text, "text/html");
        const fresh = served.getElementById("drafts");
        const cards = Array.from(drafts.querySelectorAll(".draft"));
        const now = fresh ? Array.from(fresh.querySelectorAll(".draft")) : [];
        // The run Your review previews, if there's still a review to post.
        const previews = (page) => page.getElementById("review-bar")?.getAttribute("action");
        // Posting changes the rest of the page too: the threads, and what's
        // left to post.
        const posted = (list) => list.filter((card) => card.classList.contains("posted")).length;
        const morePosted = posted(now) > posted(cards);
        const same =
          cards.length === now.length &&
          cards.every((card, i) => card.id === now[i].id) &&
          previews(document) === previews(served) &&
          !morePosted;
        if (!same && !midEdit(main) && !dialogOpen()) {
          showResults(morePosted ? "Drafts here have been posted since" : "This PR has other drafts now");
          return;
        }
        // A page kept whole was laid out as you left it, so what you were
        // reading stays put; one loaded again is laid out as you left it only
        // once it's brought up to date.
        const y = window.scrollY;
        const reading = restored && cards.find((card) => card.getBoundingClientRect().bottom > 0);
        const was = reading && { id: reading.id, top: reading.getBoundingClientRect().top };
        let all = same;
        cards.forEach(function (card) {
          const to = now.find((other) => other.id === card.id);
          if (to && !acted.has(card.id) && card.isConnected && !bringUp(card, to)) all = false;
        });
        if (was) window.scrollBy(0, document.getElementById(was.id).getBoundingClientRect().top - was.top);
        else window.scrollTo(window.scrollX, y);
        if (!all) say(COPY_FIRST, true);
      })
      .catch(function (err) {
        console.error("sanic: rereading the drafts failed", err);
        say("These drafts may be out of date: reload the page to see them as they are", true);
      })
      .then(function () {
        document.body.removeEventListener("htmx:beforeRequest", act);
      });
  }
  if (page === "pr") {
    window.addEventListener("pageshow", function (e) {
      const opened = performance.getEntriesByType("navigation")[0];
      const left = putLeftBack(e.persisted);
      if (e.persisted || left || (opened && opened.type === "back_forward")) draftsAgain(e.persisted);
    });
    document.body.addEventListener("htmx:afterSettle", function () {
      const main = document.querySelector("main");
      const ended = main && main.querySelector("[data-run-ended]");
      if (!ended) return;
      ended.removeAttribute("data-run-ended");
      if (flipping) return;
      const words = ended.textContent;
      if (!midEdit(main) && !dialogOpen()) {
        showResults(words);
        return;
      }
      const button = document.createElement("button");
      button.type = "button";
      button.className = "linkbtn";
      button.textContent = "Show the results";
      button.addEventListener("click", function () {
        showResults(words);
      });
      ended.append(" · ", button);
    });
  }

  if (page === "index" || page === "label") {
    sayPosted();
    window.addEventListener("pagehide", keepOrder);
  }

  // Desktop notifications when a run finishes, on only if this browser
  // chose them in settings. One tab, the Web Locks holder, polls
  // /runs/ended and shows what the server built; the rest wait their
  // turn. The server's answer is shown as notification text, never as
  // markup. Every tab, whatever it chose, tells the others when it comes to
  // the front, which closes the notifications they have open.
  const NOTIFY_KEY = "sanic-review.notify";
  const NOTIFY_AT_KEY = "sanic-review.notify-at";
  const NOTIFY_EVERY = 5000;
  // The longest wait between polls while the server doesn't answer: each
  // unanswered one doubles the wait, up to this.
  const NOTIFY_DOWN_MAX = 60000;
  // What a poll the server didn't answer resolves to.
  const NOTIFY_UNANSWERED = {};
  // A cursor this fresh is a tab handing over to the next one; an older
  // one is from a time nothing was watching, so its runs stay quiet.
  const NOTIFY_HANDOFF = 15000;
  // Before every run that has ended, for a store where none has.
  const NOTIFY_ORIGIN = "0~0";
  // How long a notification stays up while you're on the dashboard already,
  // when no tab will come to the front to close it.
  const NOTIFY_GLANCE_MS = 6000;

  // The choice: "off", "ephemeral" or "persistent". It lives in this page
  // alone when storage refuses it.
  let notifyHeld = "off";
  let notifyKept = true;
  function notifyChoice() {
    if (!notifyKept) return notifyHeld;
    const kept = remembered(NOTIFY_KEY);
    // What it was called before there were two ways of being on.
    if (kept === "on") return "ephemeral";
    return kept === "ephemeral" || kept === "persistent" ? kept : "off";
  }
  function notifyChoose(choice) {
    const wasOff = notifyChoice() === "off";
    notifyHeld = choice;
    remember(NOTIFY_KEY, choice);
    notifyKept = remembered(NOTIFY_KEY) === choice;
    // A turned-off, or newly turned-on, tab starts from now; one kind of
    // notification for the other carries on.
    if (wasOff || choice === "off") remember(NOTIFY_AT_KEY, "");
  }

  function notifyState() {
    if (!("Notification" in window)) return "unsupported";
    if (Notification.permission === "denied") return "blocked";
    return Notification.permission === "granted" ? notifyChoice() : "off";
  }
  function notifyOn() {
    const state = notifyState();
    return state === "ephemeral" || state === "persistent";
  }

  const NOTIFY_WORDS = {
    off: "off",
    ephemeral: "ephemeral",
    persistent: "persistent",
    blocked: "blocked by the browser: allow notifications for this site in its settings",
    unsupported: "not supported by this browser",
  };
  const notifyText = document.getElementById("notify-state");
  const notifyModes = document.getElementById("notify-modes");
  // What you picked while the browser's prompt is up, null when it isn't.
  let notifyAsking = null;
  function notifyDraw() {
    if (!notifyText || !notifyModes) return;
    const state = notifyState();
    document.getElementById("notify-nojs").hidden = true;
    document.getElementById("notify-line").hidden = false;
    const waiting = state === "off" && notifyAsking !== null && notifyAsking !== "off";
    notifyText.textContent =
      NOTIFY_WORDS[state] +
      (waiting ? " until you allow them in the browser's prompt" : "") +
      (notifyKept ? "" : " (won't be remembered in this browser)");
    notifyModes.hidden = state === "blocked" || state === "unsupported";
    notifyModes.querySelectorAll("input").forEach(function (input) {
      input.checked = input.value === (waiting ? notifyAsking : state);
    });
  }

  // "<finished_at>~<id>" in the order runs end.
  function notifyCompare(a, b) {
    const [stampA, idA] = a.split("~");
    const [stampB, idB] = b.split("~");
    if (stampA !== stampB) return stampA < stampB ? -1 : 1;
    return Number(idA) - Number(idB);
  }

  function notifySaved() {
    try {
      const saved = JSON.parse(remembered(NOTIFY_AT_KEY) || "null");
      if (saved && typeof saved.cursor === "string" && typeof saved.at === "number") return saved;
    } catch (err) {
      // A cursor that doesn't parse is none.
    }
    return null;
  }

  // Where to poll from on taking over: the last cursor if it's fresh,
  // else none, which asks the server for where things stand now.
  function notifyStart() {
    const saved = notifySaved();
    return saved && Math.abs(Date.now() - saved.at) < NOTIFY_HANDOFF ? saved.cursor : null;
  }

  // The notifications this tab opened that haven't closed.
  const notifyOpen = new Set();
  function notifyClose() {
    notifyOpen.forEach(function (n) {
      n.close();
    });
    notifyOpen.clear();
  }
  // Closes the ones open now after a glance's time.
  function notifyFade() {
    notifyOpen.forEach(function (n) {
      setTimeout(function () {
        n.close();
        notifyOpen.delete(n);
      }, NOTIFY_GLANCE_MS);
    });
  }

  // Only the tab that opened a notification can close it, and it may not be
  // the one you go to, so tabs say: "focused", as one comes to the front;
  // "shown", as one opens notifications; and "here", the answer from a tab
  // that has the focus already. Without BroadcastChannel, or where the browser
  // refuses one, each tab knows only of itself.
  let notifyChannel = null;
  function notifyListen() {
    if (notifyChannel || !("BroadcastChannel" in window)) return;
    try {
      notifyChannel = new BroadcastChannel("sanic-review.notify");
    } catch (err) {
      // Firefox throws where the site's data is blocked.
      return;
    }
    notifyChannel.onmessage = function (e) {
      if (e.data === "focused") notifyClose();
      else if (e.data === "shown" && document.hasFocus()) notifyTell("here");
      else if (e.data === "here") notifyFade();
    };
  }
  function notifyTell(what) {
    if (notifyChannel) notifyChannel.postMessage(what);
  }
  function notifyFocused() {
    notifyClose();
    notifyTell("focused");
  }

  function notifyShow(runs) {
    const state = notifyState();
    if (!notifyOn() || !runs.length) return;
    runs.forEach(function (run) {
      try {
        const n = new Notification(String(run.title), {
          body: String(run.body),
          tag: String(run.tag),
          // Not every browser and OS heeds it, and none says so.
          requireInteraction: state === "persistent",
        });
        notifyOpen.add(n);
        n.onclose = function () {
          notifyOpen.delete(n);
        };
        n.onclick = function (e) {
          e.preventDefault();
          window.focus();
          n.close();
          // Only a path on this dashboard, whatever the answer said.
          if (typeof run.href === "string" && /^\/(?![\/\\])/.test(run.href)) {
            window.location.assign(run.href);
          }
        };
      } catch (err) {
        // Some browsers refuse a page's notifications without a worker.
      }
    });
    if (document.hasFocus()) notifyFade();
    else notifyTell("shown");
  }

  // One poll from `cursor`; resolves to the cursor to ask from next,
  // nothing when the answer is unusable and the same one is asked again,
  // or NOTIFY_UNANSWERED when there was no answer.
  function notifyPoll(cursor, signal) {
    const url = "/runs/ended" + (cursor ? "?after=" + encodeURIComponent(cursor) : "");
    return fetch(url, { credentials: "same-origin", signal: signal })
      .then(function (resp) {
        return resp.ok ? resp.json() : null;
      })
      .then(function (answer) {
        if (!answer || !Array.isArray(answer.runs) || signal.aborted) return undefined;
        const next = typeof answer.cursor === "string" ? answer.cursor : NOTIFY_ORIGIN;
        // Another tab, if there's no lock to keep us apart, may have shown
        // these already.
        const saved = notifySaved();
        const seen = saved !== null && notifyCompare(saved.cursor, next) >= 0;
        if (cursor !== null && !seen) notifyShow(answer.runs);
        const keep = seen ? saved.cursor : next;
        remember(NOTIFY_AT_KEY, JSON.stringify({ cursor: keep, at: Date.now() }));
        return keep;
      })
      .catch(function () {
        // serve restarting, or the network: ask again, after a while.
        return NOTIFY_UNANSWERED;
      });
  }

  function notifyLead(ctl) {
    return new Promise(function (release) {
      let cursor = notifyStart();
      let timer = null;
      let wait = NOTIFY_EVERY;
      ctl.signal.addEventListener("abort", function () {
        clearTimeout(timer);
        release();
      });
      const tick = function () {
        if (ctl.signal.aborted) return;
        notifyPoll(cursor, ctl.signal).then(function (next) {
          if (next === NOTIFY_UNANSWERED) {
            wait = Math.min(wait * 2, NOTIFY_DOWN_MAX);
          } else {
            wait = NOTIFY_EVERY;
            if (next !== undefined) cursor = next;
          }
          if (!ctl.signal.aborted) timer = setTimeout(tick, wait);
        });
      };
      tick();
    });
  }

  let notifyWatch = null;
  function notifyStop() {
    if (notifyWatch) notifyWatch.abort();
    notifyWatch = null;
  }
  function notifySync() {
    if (!notifyOn()) {
      notifyStop();
    } else if (!notifyWatch) {
      const ctl = new AbortController();
      notifyWatch = ctl;
      if (navigator.locks && navigator.locks.request) {
        navigator.locks
          .request("sanic-review.notify", { signal: ctl.signal }, function () {
            return notifyLead(ctl);
          })
          .catch(function () {
            // Aborted while waiting its turn.
          });
      } else {
        notifyLead(ctl);
      }
    }
  }
  function notifyChanged() {
    notifyDraw();
    notifySync();
  }

  if (notifyModes) {
    notifyModes.addEventListener("change", function (e) {
      const choice = e.target.value;
      const unanswered = Notification.permission === "default";
      if (unanswered && notifyAsking !== null) {
        // The prompt is still up: its answer goes to the latest pick.
        notifyAsking = choice;
        notifyDraw();
      } else if (choice === "off" || !unanswered) {
        // Another tab's prompt may have been answered while this one's is up.
        notifyAsking = null;
        notifyChoose(choice);
        notifyChanged();
      } else {
        // The one place the browser's permission prompt is asked for, and
        // only from this pick.
        notifyAsking = choice;
        notifyDraw();
        const done = function () {
          const picked = notifyAsking;
          notifyAsking = null;
          // None if a later choice, here or in another tab, took its place.
          if (picked === "off" || (picked && Notification.permission === "granted")) notifyChoose(picked);
          notifyChanged();
        };
        Promise.resolve(Notification.requestPermission()).then(done, done);
      }
    });
  }
  window.addEventListener("storage", function (e) {
    if (e.key === NOTIFY_KEY) notifyAsking = null;
    if (e.key === NOTIFY_KEY || e.key === null) notifyChanged();
  });
  window.addEventListener("focus", notifyFocused);
  // A page that's gone can't answer a click on its notifications or close
  // them. It gives up its turn at polling too: one kept whole to go back to
  // would otherwise go on from its old cursor, however long it was away. Its
  // prompt goes with it, and may never be answered.
  window.addEventListener("pagehide", function () {
    notifyAsking = null;
    notifyStop();
    notifyClose();
    if (notifyChannel) notifyChannel.close();
    notifyChannel = null;
  });
  function notifyArrive() {
    notifyListen();
    // A page that opens in front may get no focus event.
    if (document.hasFocus()) notifyFocused();
    notifyChanged();
  }
  window.addEventListener("pageshow", function (e) {
    if (e.persisted) notifyArrive();
  });
  notifyArrive();

  // Whether this tab is in view, and how long ago it was last used, which
  // tell the server how often to sync with GitHub: a visible tab counts
  // only while it's used now and then, so one left in a covered window
  // doesn't. A report goes as visibility changes, as the page is closed,
  // and as a heartbeat every BEAT_MS while it's visible, since a tab that
  // stops reporting counts as gone (the server's timeout is a few beats).
  // Input itself only notes the time, for the next beat to carry. Times
  // are the page's own monotonic clock, so setting the wall clock can't
  // skew them. Reports are numbered, so the server can drop a beat that
  // the report that the tab was hidden overtook.
  //
  // The heartbeat is also the live refresh: its answer carries a change
  // token, and when it differs from the one the tab holds, the tab fires
  // LIVE_EVENT on the body, which every part of the page that rereads
  // itself is triggered by (`hx-trigger="sanic-change from:body, ..."`).
  // Nothing rereads on a timer. While the server doesn't answer, nothing
  // is asked of it but the heartbeat, which backs off, and the top bar
  // says so. This is registered last, so the handlers above (a card being
  // pressed holding its swap, the focus and menus kept across one) have
  // had their say on a swap before it looks.
  (function () {
    const BEAT_MS = 1000;
    // The longest wait between heartbeats while the server doesn't answer,
    // or answers with an error.
    const DOWN_MAX_MS = 8000;
    // How long a heartbeat, or the CSRF renewal it makes, waits for an
    // answer before it counts as none. A fetch has no limit of its own, so
    // one left hanging (a tunnel that stalled, a laptop that slept) would
    // hold `beating` and stop the heartbeat, and with it every reread.
    const ANSWER_MS = 15000;
    const LIVE_EVENT = "sanic-change";
    // Fired on one part alone, to ask again for a reread that didn't
    // swap or that a change overtook.
    const AGAIN_EVENT = "sanic-again";
    // How long a reread that didn't swap (it failed, or a card being
    // pressed held it) waits before it's asked again.
    const OWED_FALLBACK_MS = 15000;
    // How long after a swap that replaced a part to ask the part that took
    // its place again, so htmx has settled it.
    const OWED_SETTLE_MS = 300;
    // How long mouse clicks do nothing after a reread's swap moved what
    // was under the pointer.
    const CLICK_GUARD_MS = 500;
    // How long a reread waits for its answer. htmx sets no limit, and while
    // a part's request hangs it queues every later one behind it, so the
    // part would never reread again.
    const REREAD_MS = 30000;
    // Scrolling counts by the wheel, keys and touch that do it: a scroll
    // event also fires for the page's own scrolling, a run log following
    // its output among them.
    const INPUT = ["mousemove", "pointerdown", "keydown", "wheel", "touchstart"];
    const tab =
      window.crypto && crypto.randomUUID
        ? crypto.randomUUID()
        : String(Date.now()) + "-" + String(Math.random()).slice(2);
    // Each report's number, counting up.
    let seq = 0;
    // Moves as the tab hides, so a beat's answer that comes after is let
    // go: the tab isn't showing what it would reread.
    let hidings = 0;
    // Opening the page, or bringing it into view, is using it.
    let usedAt = performance.now();
    // Where the pointer was: a browser sends a mousemove to a resting
    // pointer when what's under it scrolls or moves, as a run log following
    // its output does, which isn't anyone using the page.
    let pointerX = null;
    let pointerY = null;
    // The token the page holds: the one it was rendered with, at first,
    // which the server took before reading anything for it.
    let token = document.body.dataset.change || null;
    let timer = null;
    let beating = false;
    // Whether the last heartbeat went unanswered.
    let down = false;
    // Whether the parts must reread at the next answer whatever its
    // token, having missed changes while the server was down.
    let stale = false;
    // How long to wait before the next heartbeat.
    let wait = BEAT_MS;
    // The parts whose reread didn't swap, each with when it was last
    // asked.
    const owed = new Map();
    // The parts with a reread on its way, and those of them a change, or
    // an ask again, reached meanwhile; see `htmx:afterRequest` below.
    const inflight = new Set();
    const behind = new WeakSet();
    // Each reread's part, by its request: once a swap has replaced the
    // part, htmx fires `htmx:afterRequest` on the nearest element left in
    // the page and names that one, not the part, as the event's `elt`.
    const partOf = new WeakMap();
    // What each reread's swap put in the page, by its request, so the
    // part that took a replaced one's place is found even without an id
    // (a run log's tail, whose next has another address).
    const putIn = new WeakMap();
    // A part that rereads itself, and can be asked again.
    const LIVE_PART = '[hx-trigger*="' + AGAIN_EVENT + '"]';
    // The last sync's age as an answer gave it, and when, to count on
    // from while the server doesn't answer.
    let synced = null;
    // The status the last answer brought, so an unchanged one isn't
    // swapped in again.
    let shownStatus = null;

    function visible() {
      return document.visibilityState === "visible";
    }
    function csrfHeaders() {
      try {
        return JSON.parse(document.body.getAttribute("hx-headers") || "{}");
      } catch (err) {
        return {};
      }
    }
    // A fetch that rejects if its answer, body included, isn't in within
    // ANSWER_MS. Aborting one that's done does nothing, so the timer is
    // left to run out rather than cleared once the headers are in.
    function timed(url, init) {
      if (typeof AbortController !== "function") return fetch(url, init);
      const ctl = new AbortController();
      setTimeout(function () {
        ctl.abort();
      }, ANSWER_MS);
      return fetch(url, Object.assign({}, init, { signal: ctl.signal }));
    }
    function send(shown, keepalive) {
      const idle = Math.round(Math.max(0, performance.now() - usedAt));
      seq += 1;
      // The report that the tab hid goes as the page may be closing, and
      // nothing waits on its answer.
      return (keepalive ? fetch : timed)("/presence", {
        method: "POST",
        credentials: "same-origin",
        headers: csrfHeaders(),
        body: new URLSearchParams({
          tab: tab,
          seq: String(seq),
          visible: shown ? "1" : "0",
          idle_ms: String(idle),
          // The token the tab holds, for the server's debug log.
          token: token || "",
        }),
        keepalive: keepalive,
      });
    }
    // A restarted server has a new CSRF token, and refuses the one the
    // page holds: take its new one, in the htmx header and every form.
    // Resolves to whether it did; rejects if the server didn't answer.
    function renewCsrf() {
      return timed("/csrf", { credentials: "same-origin" })
        .then(function (resp) {
          return resp.ok ? resp.text() : null;
        })
        .then(function (fresh) {
          if (!fresh || !/^[0-9a-f]+$/.test(fresh)) return false;
          const headers = csrfHeaders();
          headers["x-csrf-token"] = fresh;
          document.body.setAttribute("hx-headers", JSON.stringify(headers));
          document.querySelectorAll('input[name="csrf"]').forEach(function (field) {
            field.value = fresh;
          });
          return true;
        });
    }
    function ago(secs) {
      if (secs < 60) return "just now";
      if (secs < 3600) return Math.floor(secs / 60) + "m ago";
      return Math.floor(secs / 3600) + "h ago";
    }
    // The top bar's copy of a sync status that's trouble, beside its
    // counts: `words`, or nothing to hide it, marked `failed` for a sync
    // that failed.
    function sayBeside(words, failed) {
      const beside = document.getElementById("sync-trouble");
      if (!beside) return;
      beside.textContent = words;
      beside.classList.toggle("failed", failed);
    }
    // The top bar's status in the page's own words: `what` (the server is
    // down, or answering with errors) and the last sync's age, counted on.
    // It's trouble, so it shows beside the counts too.
    function sayTrouble(what) {
      const status = document.getElementById("sync-status");
      if (!status) return;
      let words = what;
      if (synced) {
        const secs = synced.secs + (performance.now() - synced.at) / 1000;
        words += " · synced " + ago(Math.floor(secs));
      }
      status.textContent = words;
      status.classList.add("trouble");
      sayBeside(words, false);
      shownStatus = null;
    }
    function showStatus(html) {
      const status = document.getElementById("sync-status");
      if (!status || typeof html !== "string" || html === shownStatus) return;
      const holder = document.createElement("template");
      holder.innerHTML = html;
      const fresh = holder.content.firstElementChild;
      if (!fresh || fresh.id !== "sync-status") return;
      status.replaceWith(fresh);
      localTimes(fresh);
      sayBeside(fresh.dataset.beside || "", fresh.classList.contains("failed"));
      shownStatus = html;
    }
    // Every part's reread asked, skipped or failed is logged at debug, so a
    // tab that fell behind leaves evidence in the console.
    function say(what, part, extra) {
      console.debug("sanic live refresh: " + what, part || "", extra || "");
    }
    function refresh() {
      stale = false;
      owed.clear();
      inflight.forEach(function (part) {
        // One whose request never went (a listener cancelled it) and that
        // has gone since is forgotten.
        if (part.isConnected) behind.add(part);
        else inflight.delete(part);
      });
      document.body.dispatchEvent(new CustomEvent(LIVE_EVENT));
    }
    // Asks `part` alone for its reread again. It doesn't bubble, so a part
    // around it isn't asked too. While the server is down or the tab
    // hidden nothing is asked: the part stays owed, due at the next
    // answered beat.
    function again(part) {
      if (!part.isConnected) {
        owed.delete(part);
        return;
      }
      if (down || !visible()) {
        say("ask again waits for an answered beat", part);
        owed.set(part, -Infinity);
        return;
      }
      say("asking again", part);
      owed.delete(part);
      if (inflight.has(part)) behind.add(part);
      part.dispatchEvent(new CustomEvent(AGAIN_EVENT));
    }
    function answered(answer, answers) {
      if (typeof answer.synced_secs === "number") {
        synced = { secs: answer.synced_secs, at: performance.now() };
      }
      showStatus(answer.status);
      const status = document.getElementById("sync-status");
      refreshing.beat(answer.refreshing === true, status ? status.textContent : "", answers);
      down = false;
      wait = BEAT_MS;
      const was = token;
      token = typeof answer.token === "string" ? answer.token : null;
      if (stale || token !== was) {
        say("change, rereading every part", null, { from: was, to: token, stale: stale });
        refresh();
      }
      const now = performance.now();
      owed.forEach(function (asked, part) {
        if (now - asked >= OWED_FALLBACK_MS) again(part);
      });
    }
    // No answer: the server is down, or the network is.
    function unanswered(answers) {
      down = true;
      stale = true;
      sayTrouble("server down");
      refreshing.beat(false, "server down", answers);
      wait = Math.min(wait * 2, DOWN_MAX_MS);
    }
    // An answer, but an error (a token refused even after renewing it, or
    // the server failing): it's up, so the status doesn't say down, but
    // nothing rereads and the heartbeat backs off the same way. Whether a
    // Refresh now goes on isn't known, so its button stops saying so.
    function refused(answers) {
      refreshing.beat(false, "server error", answers);
      if (down) sayTrouble("server error");
      down = false;
      wait = Math.min(wait * 2, DOWN_MAX_MS);
    }
    // One heartbeat, then the next a beat after its answer, so a slow
    // answer never stacks them; or, after trouble, a longer wait.
    function beat() {
      clearTimeout(timer);
      timer = null;
      if (beating || !visible()) return;
      beating = true;
      const hid = hidings;
      const answers = refreshing.answers;
      // Resolves to the answer, or null for an error status; rejects for
      // no answer.
      const once = function (renewed) {
        return send(true, false).then(function (resp) {
          if (resp.status === 403 && !renewed) {
            return renewCsrf().then(function (ok) {
              return ok ? once(true) : null;
            });
          }
          return resp.ok ? resp.json() : null;
        });
      };
      once(false)
        .then(
          function (answer) {
            if (hid !== hidings) {
              say("a beat's answer came after the tab hid, let go");
              return;
            }
            if (answer && typeof answer === "object") answered(answer, answers);
            else refused(answers);
          },
          function () {
            if (hid !== hidings) return;
            unanswered(answers);
          }
        )
        // Whatever went wrong handling the answer, the heartbeat goes on:
        // a throw left unhandled would skip the next beat for good.
        .catch(function (err) {
          console.error("sanic: handling a heartbeat's answer failed", err);
        })
        .then(function () {
          beating = false;
          if (visible()) timer = setTimeout(beat, wait);
        });
    }
    function hide() {
      hidings += 1;
      clearTimeout(timer);
      timer = null;
      send(false, true).catch(function () {});
    }
    function update() {
      if (visible()) {
        usedAt = performance.now();
        beat();
      } else {
        hide();
      }
    }
    function used(e) {
      if (e.type === "mousemove") {
        const moved =
          e.movementX || e.movementY || e.screenX !== pointerX || e.screenY !== pointerY;
        pointerX = e.screenX;
        pointerY = e.screenY;
        if (!moved) return;
      }
      usedAt = performance.now();
    }
    // A reread that didn't swap stays owed, by its part.
    const swapped = new WeakSet();
    // Whether a request event's request is a reread; `htmx:configRequest`
    // carries the request's config itself as its detail.
    function live(e) {
      const config = e.detail.requestConfig || e.detail;
      const by = config && config.triggeringEvent;
      return Boolean(by && (by.type === LIVE_EVENT || by.type === AGAIN_EVENT));
    }
    document.body.addEventListener("htmx:configRequest", function (e) {
      if (live(e) && !e.detail.timeout) e.detail.timeout = REREAD_MS;
    });
    document.body.addEventListener("htmx:beforeRequest", function (e) {
      if (!live(e)) return;
      inflight.add(e.detail.elt);
      partOf.set(e.detail.xhr, e.detail.elt);
    });
    // htmx fires it on each element the swap put in, the event's target.
    document.body.addEventListener("htmx:afterSwap", function (e) {
      if (!live(e)) return;
      swapped.add(e.detail.xhr);
      const put = putIn.get(e.detail.xhr) || [];
      put.push(e.target);
      putIn.set(e.detail.xhr, put);
    });
    // A reread that failed (an error status, no answer, or none in time)
    // is owed too, so it's asked again rather than waiting for the next
    // change; one that swapped is owed nothing more.
    document.body.addEventListener("htmx:afterRequest", function (e) {
      if (!live(e)) return;
      const part = partOf.get(e.detail.xhr) || e.detail.elt;
      const put = putIn.get(e.detail.xhr) || [];
      partOf.delete(e.detail.xhr);
      putIn.delete(e.detail.xhr);
      inflight.delete(part);
      if (swapped.has(e.detail.xhr)) {
        owed.delete(part);
      } else if (part.isConnected) {
        const xhr = e.detail.xhr;
        say(
          e.detail.successful ? "reread didn't swap, owed" : "reread failed, owed",
          part,
          e.detail.successful ? "" : { status: xhr ? xhr.status : null }
        );
        owed.set(part, performance.now());
      }
      // htmx queues the request a change asks for while the part's last is
      // on its way, but drops it if that one's swap replaced the part, and
      // its answer may predate the change. The part that took its place
      // is asked instead, once htmx has settled it: until then it hasn't
      // its triggers. One still in place has its request queued. The part
      // that took its place is what this swap put in that rereads itself,
      // else (another swap replaced it) the one with its id.
      if (!behind.has(part)) return;
      behind.delete(part);
      if (part.isConnected) return;
      const id = part.id;
      setTimeout(function () {
        let fresh = put.filter(function (el) {
          return el.isConnected && el.matches && el.matches(LIVE_PART);
        });
        if (fresh.length === 0 && id) {
          const same = document.getElementById(id);
          if (same) fresh = [same];
        }
        fresh.forEach(function (el) {
          say("a change came during the reread that replaced this part", el);
          again(el);
        });
      }, OWED_SETTLE_MS);
    });
    // Rereads swap at once, whatever the pointer or the focus is on. A
    // swap that moves what's under the pointer would turn a click meant
    // for one thing into a click on another, so for CLICK_GUARD_MS after
    // one, mouse presses and clicks do nothing, the page says so, and a
    // swallowed one shows. A swap that leaves what's under the pointer
    // where it was, or a pointer that isn't over the page, arms nothing.
    // Keys are never held: the focus is kept across the swap instead.
    let pointer = null;
    window.addEventListener(
      "pointermove",
      function (e) {
        pointer = { x: e.clientX, y: e.clientY };
      },
      { capture: true, passive: true }
    );
    window.addEventListener(
      "pointerdown",
      function (e) {
        if (e.isTrusted) pointer = { x: e.clientX, y: e.clientY };
      },
      { capture: true, passive: true }
    );
    document.addEventListener("pointerout", function (e) {
      if (!e.relatedTarget) pointer = null;
    });
    // What a click at the pointer would land on: the clickable thing
    // there, what it is, and where it sits. A row is itself by its key,
    // its words aside, since a time in it ticks; anything else is itself
    // by its words, but for a time or popover in it, which tick too.
    const CLICKABLE =
      "a[href], button, input, select, textarea, summary, label, [role=button], [tabindex], [data-row], [data-href]";
    function words(el) {
      const walker = document.createTreeWalker(el, NodeFilter.SHOW_TEXT);
      let text = "";
      while (text.length < 160 && walker.nextNode()) {
        const node = walker.currentNode;
        const ticks = node.parentElement && node.parentElement.closest("time, [role=tooltip]");
        if (!ticks || !el.contains(ticks)) text += node.data;
      }
      return text.trim().slice(0, 80);
    }
    function underPointer() {
      if (!pointer) return null;
      const at = document.elementFromPoint(pointer.x, pointer.y);
      const el = at && at.closest ? at.closest(CLICKABLE) : null;
      if (!el) return { el: null };
      const row = el.closest("[data-key]");
      const rect = el.getBoundingClientRect();
      return {
        el: el,
        what: [
          el.tagName,
          el.id,
          el.getAttribute("href") || el.getAttribute("name") || "",
          row ? row.dataset.key : "",
          el.matches("[data-row]") ? "" : words(el),
        ].join("|"),
        rect: [rect.left, rect.top, rect.width, rect.height],
      };
    }
    function moved(was, now) {
      if (!was || !now) return false;
      if (!was.el && !now.el) return false;
      if (!was.el || !now.el || was.what !== now.what) return true;
      return was.rect.some(function (v, i) {
        return Math.abs(v - now.rect[i]) >= 1;
      });
    }
    // What was under the pointer before each reread's swap, by its
    // request; looked at again as the swap lands and as it settles, since
    // settling hands classes and styles back.
    const beforeSwap = new WeakMap();
    let guardUntil = 0;
    let guardTimer = null;
    let swallowing = false;
    function guarding() {
      return performance.now() < guardUntil;
    }
    // The requests whose swap armed the guard, with their part's id, for
    // its cue.
    const armed = new WeakMap();
    function arm(part) {
      guardUntil = performance.now() + CLICK_GUARD_MS;
      say("reflow guard armed", part, { ms: CLICK_GUARD_MS });
      document.documentElement.classList.add("reflowed");
      clearTimeout(guardTimer);
      guardTimer = setTimeout(function () {
        document.documentElement.classList.remove("reflowed");
        document.querySelectorAll(".reflow").forEach(function (el) {
          el.classList.remove("reflow");
        });
      }, CLICK_GUARD_MS);
    }
    document.body.addEventListener("htmx:beforeSwap", function (e) {
      if (!live(e) || !e.detail.shouldSwap) return;
      beforeSwap.set(e.detail.xhr, { under: underPointer(), part: e.detail.target });
    });
    // The swap also fires these for what it swapped out of band (the top
    // bar's counts), which may come first.
    function landed(e) {
      if (!live(e) || !beforeSwap.has(e.detail.xhr)) return;
      const was = beforeSwap.get(e.detail.xhr);
      if (!moved(was.under, underPointer())) return;
      beforeSwap.delete(e.detail.xhr);
      armed.set(e.detail.xhr, was.part.id);
      arm(was.part);
    }
    document.body.addEventListener("htmx:afterSwap", landed);
    // The part's cue goes on once it's settled: settling hands its served
    // class back, which would take a cue put on as it landed.
    document.body.addEventListener("htmx:afterSettle", function (e) {
      landed(e);
      const part = e.target;
      if (!live(e) || !armed.has(e.detail.xhr) || !(part instanceof Element) || !guarding()) return;
      // The part, not what came out of band with it.
      if (!part.id || part.id !== armed.get(e.detail.xhr)) return;
      part.classList.remove("reflow");
      // Restarts the cue if it was still showing.
      void part.offsetWidth;
      part.classList.add("reflow");
    });
    // A press swallowed in the window takes its click with it, however
    // long it's held. A click from a key (`detail` 0) is never swallowed.
    function swallow(e) {
      if (!e.isTrusted) return;
      if (e.type === "pointerdown") swallowing = guarding();
      const pressed = e.type === "pointerdown" || e.type === "mousedown";
      const clicked = (e.type === "click" || e.type === "dblclick" || e.type === "auxclick") && e.detail > 0;
      if (!(pressed || clicked) || !(swallowing || guarding())) return;
      // Still the tab in use, though the press does nothing else.
      usedAt = performance.now();
      e.preventDefault();
      e.stopImmediatePropagation();
      if (e.type === "pointerdown") {
        say("click swallowed after reflow", e.target);
        const el = e.target instanceof Element ? e.target.closest(CLICKABLE) || e.target : null;
        if (el) {
          el.classList.remove("swallowed");
          void el.offsetWidth;
          el.classList.add("swallowed");
          setTimeout(function () {
            el.classList.remove("swallowed");
          }, CLICK_GUARD_MS);
        }
      }
      if (clicked) swallowing = false;
    }
    ["pointerdown", "mousedown", "click", "dblclick", "auxclick"].forEach(function (type) {
      window.addEventListener(type, swallow, true);
    });
    INPUT.forEach(function (type) {
      window.addEventListener(type, used, { capture: true, passive: true });
    });
    document.addEventListener("visibilitychange", update);
    window.addEventListener("pagehide", hide);
    window.addEventListener("pageshow", function (e) {
      if (e.persisted) update();
    });
    update();
  })();
})();
