"use strict";
// Renders the settings the app describes and sends back what changed. It holds no rules of its
// own that matter: the app validates everything before writing.
(() => {
  const $ = (id) => document.getElementById(id);
  const send = (message) => window.ipc.postMessage(JSON.stringify(message));
  const keysBox = $("keys");
  let settings = null;
  let controls = new Map();
  let removed = new Set();
  let pending = [];

  const element = (tag, props = {}, ...children) => {
    const node = Object.assign(document.createElement(tag), props);
    node.append(...children);
    return node;
  };

  const notice = (text, bad = false) => {
    $("notice").textContent = text;
    $("notice").classList.toggle("bad", bad);
    $("notice").hidden = !text;
    if (text) $("notice").scrollIntoView({ block: "nearest" });
  };

  const select = (name) => {
    for (const tab of ["settings", "doctor", "activity"]) {
      $("tab-" + tab).setAttribute("aria-selected", String(tab === name));
      $("panel-" + tab).hidden = tab !== name;
    }
    $("save").hidden = $("reload").hidden = name !== "settings";
  };

  // One control per kind: how to show a value and how to read it back. `read` may throw.
  const lines = (text) => text.split(/[\s,]+/).filter(Boolean);
  const makeControl = (field, value) => {
    const kind = field.kind;
    const text = (type, shown) => element("input", { type, value: shown, spellcheck: false });
    switch (kind.type) {
      case "bool": {
        const input = element("input", { type: "checkbox", checked: value });
        return { input, read: () => input.checked };
      }
      case "tristate": {
        const input = element("select");
        for (const [v, label] of [["null", "Profile default"], ["true", "Allowed"], ["false", "Refused"]])
          input.append(element("option", { value: v, textContent: label }));
        input.value = String(value);
        return { input, read: () => JSON.parse(input.value) };
      }
      case "choice": {
        const input = element("select");
        for (const option of kind.options) input.append(element("option", { value: option, textContent: option }));
        input.value = value;
        return { input, read: () => input.value };
      }
      case "number": {
        const input = text("number", String(value));
        Object.assign(input, { min: kind.min, max: kind.max, step: 1 });
        return { input, read: () => (input.value.trim() === "" ? null : Number(input.value)) };
      }
      case "networks": {
        const input = element("textarea", { value: value.join("\n"), spellcheck: false });
        return { input, read: () => lines(input.value) };
      }
      case "ports": {
        const input = text("text", value.join(", "));
        return { input, read: () => lines(input.value).map((p) => (/^\d+$/.test(p) ? Number(p) : p)) };
      }
      case "secret": {
        const input = text("password", "");
        input.placeholder = value.set ? "Set. Type to replace it." : "Not set";
        input.autocomplete = "new-password";
        return { input, secret: true, isSet: value.set, clear: false };
      }
      default: {
        const input = text("text", value);
        return { input, read: () => input.value.trim() };
      }
    }
  };

  const render = () => {
    controls = new Map();
    removed = new Set();
    pending = [];
    const groups = $("groups");
    groups.replaceChildren();
    for (const group of settings.groups) {
      const box = element("fieldset", {}, element("legend", { textContent: group.title }));
      for (const field of group.fields) {
        const control = makeControl(field, settings.values[field.key]);
        const id = "f-" + field.key.replaceAll(".", "-");
        control.input.id = id;
        control.input.setAttribute("aria-describedby", id + "-help");
        control.error = element("p", { className: "error", hidden: true });
        const row = element("div", { className: "row" },
          element("label", { htmlFor: id, textContent: field.label }), control.input);
        if (control.secret && control.isSet) {
          const clear = element("button", { type: "button", textContent: "Remove" });
          clear.addEventListener("click", () => {
            control.clear = !control.clear;
            control.input.disabled = control.clear;
            clear.textContent = control.clear ? "Keep" : "Remove";
          });
          row.append(clear);
        }
        row.append(element("p", { className: "help", id: id + "-help", textContent: field.help }), control.error);
        box.append(row);
        controls.set(field.key, control);
      }
      groups.append(box);
      if (group.title === "Security") groups.append(keysBox);
    }
    const bind = controls.get("server.bind").input;
    bind.addEventListener("input", followBind);
    followBind();
    renderKeys();
  };

  const isLoopback = (address) => /^(127\.|\[::1\]|\[0*:0*:0*:0*:0*:0*:0*:0*1\])/.test(address.trim());

  // Anything but loopback forces the shared profile and needs a key. The app enforces it too.
  const followBind = () => {
    const profile = controls.get("security.profile").input;
    const address = controls.get("server.bind").input.value;
    const exposed = /:\d+$/.test(address.trim()) && !isLoopback(address);
    if (exposed) profile.value = "shared";
    profile.disabled = exposed;
    const keys = settings.apiKeys.length - removed.size + pending.length;
    if (exposed)
      notice("This address is reachable from your network, so the profile is set to shared"
        + (keys ? "." : " and you need at least one API key: generate one below."));
    else if ($("notice").textContent.startsWith("This address is reachable")) notice("");
  };

  const renderKeys = () => {
    const list = $("key-list");
    list.replaceChildren();
    settings.apiKeys.forEach((key, index) => {
      const button = element("button", { type: "button", textContent: removed.has(index) ? "Keep" : "Remove" });
      button.addEventListener("click", () => {
        if (!removed.delete(index)) removed.add(index);
        renderKeys();
        followBind();
      });
      const item = element("li", {},
        element("span", { className: "who", textContent: `${key.principal} (hash ${key.fingerprint}…)` }), button);
      item.classList.toggle("removed", removed.has(index));
      list.append(item);
    });
    for (const key of pending) {
      const copy = element("button", { type: "button", textContent: "Copy" });
      copy.addEventListener("click", () => send({ cmd: "copy-key", id: key.id }));
      const discard = element("button", { type: "button", textContent: "Discard" });
      discard.addEventListener("click", () => {
        send({ cmd: "discard-key", id: key.id });
        pending = pending.filter((k) => k !== key);
        renderKeys();
        followBind();
      });
      list.append(element("li", {},
        element("span", { className: "who" },
          `${key.principal}: copy it now, it is not shown again after saving. `,
          element("code", { textContent: key.key })), copy, discard));
    }
  };

  const edits = (confirmed) => {
    const values = {};
    const secrets = {};
    for (const [key, control] of controls) {
      if (control.secret) {
        if (control.clear) secrets[key] = { op: "clear" };
        else if (control.input.value) secrets[key] = { op: "set", value: control.input.value };
        continue;
      }
      const value = control.read();
      if (JSON.stringify(value) !== JSON.stringify(settings.values[key])) values[key] = value;
    }
    return { revision: settings.revision, values, secrets, remove_keys: [...removed], confirmed };
  };

  const showProblems = (problems) => {
    for (const control of controls.values()) {
      control.error.hidden = true;
      control.input.removeAttribute("aria-invalid");
    }
    const rest = [];
    let first = null;
    for (const { key, message } of problems) {
      const control = controls.get(key);
      if (!control) { rest.push(key ? `${key}: ${message}` : message); continue; }
      control.error.textContent = message;
      control.error.hidden = false;
      control.input.setAttribute("aria-invalid", "true");
      first ??= control.input;
    }
    if (problems.length)
      notice(["Nothing was saved. Please correct:", ...rest].join("\n"), true);
    if (first) first.focus();
  };

  const save = (confirmed = []) => {
    notice("");
    showProblems([]);
    send({ cmd: "save", edits: edits(confirmed) });
  };

  const handlers = {
    settings(event) {
      settings = event.settings;
      $("path").textContent = settings.path + (settings.exists ? "" : " (created when you save)");
      $("form").hidden = false;
      $("unreadable").hidden = true;
      $("save").disabled = false;
      render();
      if (event.saved) {
        notice("Saved." + (event.backup ? ` The previous version is ${event.backup}.` : "")
          + (event.running ? " Restart the service to apply the changes." : ""));
        $("restart").hidden = !event.running;
      } else {
        notice("");
      }
    },
    unreadable(event) {
      $("path").textContent = event.path;
      $("form").hidden = true;
      $("unreadable").textContent = event.message + "\n\nCorrect it with “Edit config file”, then reload.";
      $("unreadable").hidden = false;
      $("save").disabled = true;
    },
    unchanged() { notice("Nothing to save."); },
    invalid(event) { showProblems(event.problems); },
    failed(event) { notice(event.message, true); },
    confirm(event) {
      $("confirm-list").replaceChildren(...event.weakenings.map((w) => element("li", { textContent: w.message })));
      $("confirm-yes").onclick = () => { $("confirm").close(); save(event.weakenings.map((w) => w.id)); };
      $("confirm").showModal();
    },
    key(event) {
      pending.push(event);
      $("principal").value = "";
      renderKeys();
      followBind();
    },
    copied() { notice("Copied."); },
    show(event) { select(event.tab); },
    doctor(event) {
      $("doctor").textContent = event.text;
      $("run-doctor").disabled = event.busy;
    },
    activity(event) {
      $("activity").textContent = event.text;
      if (event.applied) { $("restart").hidden = true; notice(""); }
      $("restart").disabled = event.busy;
    },
  };
  window.ferrocrawl = { receive: (event) => handlers[event.event]?.(event) };

  for (const tab of ["settings", "doctor", "activity"])
    $("tab-" + tab).addEventListener("click", () => select(tab));
  $("save").addEventListener("click", () => save());
  $("form").addEventListener("submit", (e) => { e.preventDefault(); save(); });
  $("reload").addEventListener("click", () => send({ cmd: "load" }));
  $("restart").addEventListener("click", () => send({ cmd: "restart" }));
  $("run-doctor").addEventListener("click", () => send({ cmd: "doctor" }));
  $("open-config").addEventListener("click", () => send({ cmd: "open-config" }));
  $("generate").addEventListener("click", () => send({ cmd: "generate-key", principal: $("principal").value }));
  $("confirm-no").addEventListener("click", () => $("confirm").close());
  send({ cmd: "load" });
})();
