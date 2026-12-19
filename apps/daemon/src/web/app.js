"use strict";
const $ = (s) => document.querySelector(s),
  dialog = $("dialog"),
  detail = $("#detail"),
  rows = $("#rows"),
  actions = $("#actions"),
  search = $("#search");
let token = "",
  page = "Servers",
  space = "",
  epoch = 0,
  timer,
  snapshot = "";
const groups = {
  Gateway: ["Servers", "Catalog", "Library", "Built-ins"],
  Access: ["Clients", "Credentials", "Approvals"],
  Routing: ["Spaces", "Feature sets", "Workspaces"],
  System: ["Logs", "Configuration", "Diagnostics"],
};
function el(tag, text, cls) {
  const e = document.createElement(tag);
  if (text != null) e.textContent = text;
  if (cls) e.className = cls;
  return e;
}
function report(err) {
  const n = dialog.open ? $("#dialogError") : $("#notice");
  n.textContent = err.message || err;
  n.hidden = false;
  if (n.id === "notice") {
    clearTimeout(timer);
    timer = setTimeout(() => (n.hidden = true), 5500);
  }
}
function button(title, action, cls) {
  const b = el("button", title, cls);
  b.type = "button";
  b.onclick = async () => {
    b.disabled = true;
    try {
      await action();
    } catch (e) {
      report(e);
    } finally {
      b.disabled = false;
    }
  };
  return b;
}
function logout() {
  token = "";
  epoch++;
  dialog.close();
  rows.replaceChildren();
  $("#shell").hidden = true;
  $("#login").hidden = false;
  $("#token").value = "";
  $("#token").focus();
}
async function api(method, params = {}) {
  const r = await fetch("/api/" + method, {
    method: "POST",
    headers: {
      "Content-Type": "application/json",
      Authorization: "Bearer " + token,
    },
    body: JSON.stringify(params),
    redirect: "error",
  });
  if (r.status === 401) {
    logout();
    throw Error("Check the administrator token and console origin.");
  }
  const body = await r.json().catch(() => null);
  if (!r.ok) throw Error(body?.error || "Request failed (" + r.status + ")");
  return body;
}
function modal(title, ...items) {
  $("dialog h2").textContent = title;
  detail.replaceChildren(...items);
  const e = el("p", "", "danger");
  e.id = "dialogError";
  e.role = "alert";
  detail.append(e);
  if (!dialog.open) dialog.showModal();
}
dialog.onclose = () => detail.replaceChildren();
$("#close").onclick = () => dialog.close();
function view(title, data) {
  const text = typeof data === "string" ? data : JSON.stringify(data, null, 2);
  modal(
    title,
    el("pre", text),
    button("Copy", async () => {
      await navigator.clipboard.writeText(text);
      $("#dialogError").textContent = "Copied";
    }),
  );
}
function form(title, fields, submit, initial = {}, hint = "") {
  const f = el("form"),
    inputs = [];
  for (const [key, label, kind, optional] of fields) {
    const l = el("label", label),
      node = el(
        Array.isArray(kind) ? "select" : kind === "json" ? "textarea" : "input",
      );
    if (Array.isArray(kind))
      for (const option of kind)
        node.add(
          new Option(...(Array.isArray(option) ? option : [option, option])),
        );
    if (kind === "json") {
      node.spellcheck = false;
      node.placeholder = key === "args" ? '["--stdio"]' : '{"KEY": "value"}';
    }
    if (kind === "number") node.type = "number";
    if (key in initial)
      node.value =
        kind === "json" ? JSON.stringify(initial[key], null, 2) : initial[key];
    node.name = key;
    node.required = !optional;
    node.autocomplete = "off";
    l.append(node);
    f.append(l);
    inputs.push([key, node, kind]);
  }
  const save = el("button", "Continue", "primary");
  f.append(save);
  f.onsubmit = async (ev) => {
    ev.preventDefault();
    save.disabled = true;
    try {
      const data = {};
      for (const [key, node, kind] of inputs) {
        const v = node.value.trim();
        if (v)
          data[key] =
            kind === "json" ? JSON.parse(v) : kind === "number" ? Number(v) : v;
      }
      await submit(data);
    } catch (e) {
      report(e);
    } finally {
      save.disabled = false;
    }
  };
  modal(title, el("p", hint), f);
}
async function run(method, p = {}, show = false) {
  let result;
  try {
    result = await api(method, p);
  } catch (error) {
    if (method === "servers.create") {
      // A handshake can fail after the definition has already been saved.
      await refresh();
      if (
        (await api("servers.list", { space_id: p.space_id })).some(
          (row) => row.server_id === p.server_id && !row.enabled,
        )
      ) {
        dialog.close();
        report(
          new Error("Server saved but connection failed. " + error.message),
        );
        return;
      }
    }
    throw error;
  }
  if (show || result?.api_key)
    view(
      result?.api_key ? "Save this key now" : "Result",
      result?.api_key || result.content || result,
    );
  else {
    dialog.close();
    report("Saved");
  }
  await refresh();
}
function edit(
  label,
  method,
  fields,
  params = {},
  initial = {},
  hint = "",
  show = false,
) {
  return button(label, () =>
    form(
      label,
      fields,
      (d) => run(method, { ...params, ...d }, show),
      initial,
      hint,
    ),
  );
}
function remove(label, method, p) {
  return button(
    label,
    () => {
      if (confirm(label + "? This takes effect immediately."))
        return run(method, p);
    },
    "danger",
  );
}
const nameField = ["name", "Name"],
  serverField = ["server_id", "Server ID"],
  json = (k, l, optional = true) => [k, l + " (JSON)", "json", optional];
function add(...items) {
  actions.append(...items);
}
function row(name, desc, buttons = [], status = "", container = rows) {
  const e = el("div", null, "row"),
    label = el("div"),
    tools = el("div", null, "tools");
  label.append(el("strong", name), el("small", desc));
  tools.append(...buttons);
  e.append(label);
  if (status)
    e.append(el("span", status.replaceAll("_", " "), "badge " + status));
  e.append(tools);
  container.append(e);
}
function filter() {
  for (const r of rows.children)
    r.hidden = !r.textContent
      .toLowerCase()
      .includes(search.value.toLowerCase());
}
search.oninput = filter;
function stats(obj) {
  const block = $("#metrics");
  block.replaceChildren();
  for (const [k, v] of Object.entries(obj)) {
    const d = el("div", k, "stat");
    d.append(el("b", v));
    block.append(d);
  }
}
async function signInServer(p) {
  const { authorization_url } = await api("servers.authenticate", p);
  const url = new URL(authorization_url);
  if (
    url.protocol !== "https:" &&
    !(
      /^http:$/.test(url.protocol) &&
      ["localhost", "127.0.0.1"].includes(url.hostname)
    )
  )
    throw Error("Insecure sign-in URL");
  const link = el("a", "Open " + url.host);
  link.href = url.href;
  link.target = "_blank";
  link.rel = "noopener noreferrer";
  modal(
    "Authorize " + p.server_id,
    el("p", "Complete sign-in in a new tab, then check the server status."),
    link,
  );
}
function serverDialog(s, p, path) {
  const b = el("div", null, "tools");
  b.append(
    button("Features", async () =>
      view("Features", await api("servers.features", p)),
    ),
    button("Details", async () =>
      view("Details", await api("servers.inspect", p)),
    ),
    button("Logs", async () => view("Server logs", await api("logs.list", p))),
    edit(
      "Configure",
      "servers.configure",
      [
        json("inputs", "Inputs"),
        json("env", "Environment"),
        json("args", "Arguments"),
        json("headers", "Headers"),
      ],
      p,
      {},
      "Enter changed keys only. Use null to remove a key. Restart to apply changes.",
    ),
    button("Link profile", async () => {
      const profiles = await api("manage.profiles");
      form(
        "Credential profile",
        [
          [
            "profile_id",
            "Profile",
            [
              ["Unlink", "none"],
              ...profiles
                .filter((x) => x.server_id === p.server_id)
                .map((x) => [x.name, x.id]),
            ],
          ],
        ],
        (d) =>
          run("manage.link", {
            ...p,
            profile_id: d.profile_id === "none" ? null : d.profile_id,
          }),
      );
    }),
    edit(
      "Export",
      "config.export",
      [["format", "Format", ["cursor", "claude", "vscode"]]],
      p,
      {},
      "Secrets are omitted.",
      true,
    ),
    button("Authenticate", () => signInServer(p)),
    button("Restart", () => run("manage.restart", p)),
    remove("Remove server", "servers.remove", p),
  );
  modal(s.name, el("pre", path), el("p", s.message || s.server_id), b);
}
async function render(ticket) {
  const current = page,
    sp = { space_id: space };
  const method = {
    Servers: "servers.list",
    Catalog: "registry.list",
    Library: "library.list",
    "Built-ins": "manage.builtins",
    Clients: "clients.list",
    Credentials: "manage.profiles",
    Approvals: "manage.approvals",
    Spaces: "spaces.list",
    "Feature sets": "feature-sets.list",
    Workspaces: "workspaces.list",
    Logs: "servers.list",
    Configuration: "port.get",
    Diagnostics: "doctor",
  }[current];
  const data = await api(
    method,
    ["Servers", "Logs", "Feature sets", "Workspaces", "Built-ins"].includes(
      page,
    )
      ? sp
      : {},
  );
  if (ticket !== epoch) return;
  const state = JSON.stringify([current, space, data]);
  if (state === snapshot) return;
  snapshot = state;
  rows.replaceChildren();
  actions.replaceChildren();
  stats({});
  search.hidden = !Array.isArray(data);
  if (page === "Servers") {
    stats({
      Installed: data.length,
      Connected: data.filter((x) => x.status === "connected").length,
      "Needs sign-in": data.filter((x) => x.status === "auth_required").length,
    });
    const create = edit(
      "Add server",
      "servers.create",
      [
        serverField,
        ["url", "HTTP URL", null, true],
        ["command", "Stdio command", null, true],
        json("args", "Arguments"),
        json("headers", "Headers"),
        json("env", "Environment"),
        json("inputs", "Inputs"),
      ],
      { ...sp, enable: true },
      {},
      "Enter a URL or a trusted executable. Commands run with the daemon’s permissions.",
    );
    create.className = "primary";
    add(create);
    for (const s of data) {
      const p = { ...sp, server_id: s.server_id },
        path = "/mcp";
      const tools = [
        button(s.enabled ? "Disable" : "Enable", () =>
          run(s.enabled ? "servers.disable" : "servers.enable", p),
        ),
        button("Manage", () => serverDialog(s, p, path)),
      ];
      if (s.status === "auth_required")
        tools.unshift(button("Sign in", () => signInServer(p), "primary"));
      row(s.name, path, tools, s.status);
    }
  } else if (page === "Clients") {
    add(
      edit(
        "Create client",
        "clients.create",
        [nameField],
        { client_type: "custom" },
        {},
        "Save the API key when it appears. Review the client’s grants before sharing it.",
      ),
    );
    for (const c of data) {
      const id = c.id;
      row(c.name, id, [
        button("Keys", async () => {
          const list = el("div");
          for (const k of await api("manage.keys", { id }))
            row(
              k.label || k.key_prefix,
              k.key_prefix,
              k.revoked
                ? []
                : [remove("Revoke", "manage.revoke", { id: k.key_id })],
              k.revoked ? "revoked" : "active",
              list,
            );
          modal(
            c.name,
            list,
            edit("Issue key", "manage.issue", [["label", "Label"]], { id }),
          );
        }),
        edit(
          "Pin space",
          "manage.lock",
          [["space_id", "Space ID", null, true]],
          { id },
          { space_id: c.locked_space_id || "" },
          "Leave blank to release the pin.",
        ),
        remove("Delete", "clients.delete", { id }),
      ]);
    }
  } else if (page === "Credentials") {
    add(
      edit("New profile", "manage.profile-create", [
        nameField,
        serverField,
        json("values", "Secret values", false),
      ]),
    );
    for (const c of data)
      row(c.name, c.server_id + " · " + (c.input_keys || []).join(", "), [
        edit("Rename", "manage.profile-rename", [nameField], { id: c.id }, c),
        edit(
          "Rotate",
          "manage.profile-update",
          [nameField, json("values", "Replacement secrets", false)],
          { id: c.id },
          c,
          "Replaces the profile and reconnects linked servers.",
        ),
        remove("Delete", "manage.profile-delete", { id: c.id }),
      ]);
  } else if (page === "Approvals") {
    for (const c of data.consents) {
      const respond = async (approve) => {
        const answer = await api("manage.consent", { id: c.id, approve });
        const link = el("a", "Return to client");
        link.href = answer.redirect;
        link.rel = "noreferrer";
        link.target = "_blank";
        modal("Complete client sign-in", link);
        await refresh();
      };
      row(c.name || c.client, c.redirect, [
        button("Review", () =>
          modal(
            "Client sign-in",
            el(
              "p",
              "Approve only a request you initiated. Match the request ID, client ID and callback address.",
            ),
            el("pre", JSON.stringify(c, null, 2)),
            button("Deny", () => respond(false)),
            button("Approve", () => respond(true), "primary"),
          ),
        ),
      ]);
    }
    for (const r of data.requests)
      row(r.payload.summary, r.client_id, [
        button("Review", () => {
          const decide = (decision) =>
            run("manage.respond", { id: r.request_id, decision });
          modal(
            "Review request",
            el("pre", JSON.stringify(r, null, 2)),
            button("Deny", () => decide("deny")),
            button("Allow once", () => decide("allow_once"), "primary"),
            ...(r.payload.allow_always
              ? [
                  button("Allow for session", () =>
                    decide("always_for_this_session_and_client"),
                  ),
                ]
              : []),
          );
        }),
      ]);
    for (const grant of data.grants)
      row(grant[1], grant.join(" · "), [
        remove("Revoke", "manage.forget", { grant }),
      ]);
  } else if (page === "Built-ins") {
    for (const b of data) {
      const toggle = (v, tool) =>
        button(v ? "Disable" : "Enable", () =>
          run("manage.toggle", { ...sp, server_id: b.id, enabled: !v, tool }),
        );
      row(
        b.name,
        b.description,
        [toggle(b.enabled)],
        b.enabled ? "enabled" : "disabled",
      );
      for (const t of b.tools)
        row(t.name, t.description, [toggle(t.enabled, t.name)]);
    }
  } else if (page === "Spaces") {
    add(edit("New space", "spaces.create", [nameField]));
    for (const s of data) {
      const p = { space_id: s.id };
      row(
        s.name,
        s.id,
        [
          button("Directories", async () => {
            const list = el("div");
            for (const d of await api("base-dirs.list", p))
              row(
                d.path,
                d.id,
                [remove("Remove", "base-dirs.remove", { id: d.id })],
                "",
                list,
              );
            modal(
              "Base directories",
              list,
              edit(
                "Add directory",
                "base-dirs.add",
                [["path", "Absolute path"]],
                p,
              ),
            );
          }),
          edit("Rename", "manage.rename", [nameField], { id: s.id }, s),
          ...(s.is_default
            ? []
            : [
                button("Make default", () => run("spaces.set-default", p)),
                remove("Delete", "spaces.delete", p),
              ]),
        ],
        s.is_default ? "default" : "",
      );
    }
  } else if (page === "Feature sets") {
    add(edit("New feature set", "feature-sets.create", [nameField], sp));
    for (const f of data) {
      const p = { ...sp, feature_set_id: f.id };
      row(f.name, f.id, [
        button("Members", async () =>
          view(f.name, await api("feature-sets.get", { id: f.id })),
        ),
        edit(
          "Add rule",
          "feature-sets.add-member",
          [
            serverField,
            ["mode", "Mode", ["include", "exclude"]],
            ["name", "Name contains", null, true],
          ],
          p,
        ),
        edit(
          "Remove member",
          "feature-sets.remove-member",
          [["feature_id", "Feature ID"]],
          p,
        ),
        edit("Rename", "feature-sets.update", [nameField], { id: f.id }, f),
        remove("Delete", "feature-sets.delete", { id: f.id }),
      ]);
    }
  } else if (page === "Workspaces") {
    add(
      edit(
        "Bind workspace",
        "workspaces.bind",
        [
          ["path", "Root or identifier"],
          ["binding_type", "Type", ["path", "id"]],
          json("feature_set_ids", "Feature set IDs", false),
        ],
        sp,
        { feature_set_ids: [] },
      ),
      edit(
        "Client snippet",
        "workspace.config",
        [
          ["path", "Workspace path"],
          ["client", "Client", ["cursor", "claude-code", "vscode", "opencode"]],
        ],
        {},
        {},
        "",
        true,
      ),
    );
    for (const w of data)
      row(w.workspace_root, w.feature_set_ids.join(", "), [
        remove("Unbind", "workspaces.unbind", { id: w.id }),
      ]);
  } else if (page === "Logs") {
    add(
      edit(
        "Retention",
        "manage.retention",
        [["days", "Days to keep (0 keeps all)", "number"]],
        {},
        {},
        "Saving immediately deletes logs older than this limit.",
      ),
    );
    for (const s of data)
      row(s.name, s.server_id, [
        remove("Clear logs", "manage.clear", { ...sp, server_id: s.server_id }),
        button("View logs", async () =>
          view(
            s.name,
            await api("logs.list", {
              ...sp,
              server_id: s.server_id,
              limit: 200,
            }),
          ),
        ),
      ]);
  } else if (page === "Catalog") {
    add(
      button("Refresh catalog", async () => {
        await api("registry.list", { refresh: true });
        await refresh();
      }),
    );
    for (const d of data)
      row(
        d.name,
        d.id + " · " + d.transport + " · " + d.auth,
        [
          button("Details", () => view(d.name, d)),
          edit(
            "Install",
            "servers.add",
            [json("inputs", "Inputs")],
            { ...sp, server_id: d.id },
            {},
            "Review this definition and publisher before enabling it.",
          ),
        ],
        d.installed ? "installed" : "",
      );
  } else if (page === "Library") {
    const save = (d) =>
      edit(
        d ? "Edit" : "Save definition",
        "library.save",
        [json("definition", "Server definition", false)],
        {},
        d ? { definition: d } : {},
      );
    add(save());
    for (const d of data)
      row(d.name, d.id, [
        save(d),
        remove("Delete", "library.delete", { server_id: d.id }),
      ]);
  } else if (page === "Configuration") {
    row("Gateway port", data.active_port + " · Changes apply after restart", [
      edit("Change", "port.set", [["port", "Port", "number"]]),
      button("Reset", () => run("port.clear")),
    ]);
    row(
      "Server configuration",
      "Import an mcpServers JSON file on the daemon host.",
      [
        edit(
          "Validate",
          "config.validate",
          [["file", "Absolute path"]],
          {},
          {},
          "",
          true,
        ),
        button("Paste JSON", () =>
          form(
            "Preview configuration",
            [json("document", "Configuration with mcpServers", false)],
            async (d) => {
              const preview = await api("manage.import", {
                ...sp,
                ...d,
                dry_run: true,
              });
              modal(
                "Confirm replacement",
                el(
                  "p",
                  "Review commands, environment names and removals. Only apply a configuration you trust.",
                ),
                el("pre", JSON.stringify(preview, null, 2)),
                button(
                  "Apply import",
                  () =>
                    run("manage.import", { ...sp, ...d, dry_run: false }, true),
                  "primary",
                ),
              );
            },
          ),
        ),
        button("Import", () =>
          form("Preview import", [["file", "Absolute path"]], async (d) => {
            const preview = await api("config.import", {
              ...sp,
              ...d,
              dry_run: true,
            });
            modal(
              "Confirm changes",
              el("pre", JSON.stringify(preview, null, 2)),
              button(
                "Apply import",
                () => run("config.import", { ...sp, ...d }, true),
                "primary",
              ),
            );
          }),
        ),
        button("Export", () => run("config.export-space", sp, true)),
      ],
    );
  } else if (page === "Diagnostics") {
    for (const c of data.checks)
      row(c.id, c.message + " " + (c.hint || ""), [], c.status);
  }
  if (!rows.children.length)
    rows.append(
      el(
        "div",
        page === "Servers"
          ? "Add an HTTP or stdio server to this space."
          : "No entries yet.",
        "empty",
      ),
    );
  filter();
}
async function refresh() {
  const ticket = ++epoch;
  const [status, spaces] = await Promise.all([
    api("status"),
    api("spaces.list"),
  ]);
  if (ticket !== epoch) return;
  $("#health").textContent = status.gateway_url;
  $("#version").textContent = "v" + status.version;
  if (!spaces.some((s) => s.id === space))
    space = (spaces.find((s) => s.is_default) || spaces[0])?.id;
  $("#space").replaceChildren(
    ...spaces.map((s) => new Option(s.name, s.id, false, s.id === space)),
  );
  await render(ticket);
}
async function openPage(title) {
  page = title;
  $("#title").textContent = title;
  search.value = "";
  search.placeholder = "Search " + title.toLowerCase();
  for (const b of document.querySelectorAll("nav button"))
    b.classList.toggle("active", b.textContent === title);
  rows.replaceChildren();
  actions.replaceChildren();
  stats({});
  snapshot = "";
  await refresh();
}
for (const [label, names] of Object.entries(groups))
  $("nav").append(
    el("small", label),
    ...names.map((n) => button(n, () => openPage(n))),
  );
$("#space").onchange = (e) => {
  space = e.target.value;
  openPage(page).catch(report);
};
$("#refresh").onclick = () => refresh().catch(report);
$("#logout").onclick = logout;
$("#signin").onsubmit = async (e) => {
  e.preventDefault();
  token = $("#token").value.trim();
  $("#error").textContent = "";
  try {
    await api("ping");
    $("#login").hidden = true;
    $("#shell").hidden = false;
    $("#token").value = "";
    const target = location.pathname.match(/^\/auth\/([^/]+)$/);
    space = new URLSearchParams(location.search).get("space") || "";
    await openPage("Servers");
    if (target) {
      const server_id = decodeURIComponent(target[1]);
      modal(
        "Authorize " + server_id,
        el("p", "Start sign-in for the selected server?"),
        button(
          "Continue",
          () => signInServer({ space_id: space, server_id }),
          "primary",
        ),
      );
    }
  } catch (err) {
    if ($("#login").hidden) report(err);
    else $("#error").textContent = err.message;
  }
};
setInterval(() => {
  if (
    token &&
    !dialog.open &&
    !document.hidden &&
    ["Servers", "Approvals"].includes(page)
  )
    refresh().catch(report);
}, 5000);
