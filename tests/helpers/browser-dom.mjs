import { readFileSync } from "node:fs";
import path from "node:path";
import { fileURLToPath } from "node:url";

const __dirname = path.dirname(fileURLToPath(import.meta.url));

function createClassList(initial = []) {
  const classes = new Set(initial.filter(Boolean));
  return {
    add(name) {
      classes.add(name);
    },
    toggle(name, force) {
      if (force === undefined) {
        if (classes.has(name)) {
          classes.delete(name);
          return false;
        }
        classes.add(name);
        return true;
      }
      if (force) {
        classes.add(name);
        return true;
      }
      classes.delete(name);
      return false;
    },
    contains(name) {
      return classes.has(name);
    },
  };
}

function createElement({ id = null, dataset = {}, classes = [] } = {}) {
  return {
    id,
    dataset: { ...dataset },
    style: {},
    value: "",
    innerHTML: "",
    textContent: "",
    onclick: null,
    classList: createClassList(classes),
    listeners: new Map(),
    addEventListener(type, handler) {
      this.listeners.set(type, handler);
    },
    querySelector() {
      return null;
    },
    querySelectorAll() {
      return [];
    },
    closest() {
      return null;
    },
    getBoundingClientRect() {
      return { left: 0, top: 0, width: 100, height: 40 };
    },
    setAttribute() {},
    clientWidth: 100,
    clientHeight: 40,
  };
}

function createResponse(payload) {
  return {
    ok: true,
    async json() {
      return payload;
    },
  };
}

export function createBrowserTestEnvironment({ elementIds = [] } = {}) {
  const elements = new Map();
  const tabButtons = ["overview", "memories", "maintenance", "episodes", "drilldown"].map((tab) =>
    createElement({ dataset: { tab }, classes: ["tab"] }),
  );
  for (const id of [
    "view-overview",
    "view-memories",
    "view-maintenance",
    "view-episodes",
    "view-drilldown",
    "status-pill",
    "scope-pill",
    "tabs",
  ]) {
    elements.set(id, createElement({ id }));
  }
  for (const id of elementIds) {
    if (!elements.has(id)) {
      elements.set(id, createElement({ id }));
    }
  }
  const document = {
    body: createElement(),
    getElementById(id) {
      return elements.get(id) ?? null;
    },
    querySelectorAll(selector) {
      if (selector === ".tab") {
        return tabButtons;
      }
      return [];
    },
  };
  const history = { replaceState() {} };
  return { elements, document, history };
}

export function createAppRunner() {
  const AsyncFunction = Object.getPrototypeOf(async function () {}).constructor;
  const appSource = readFileSync(
    path.resolve(__dirname, "../../browser/app.js"),
    "utf8",
  );
  const runApp = new AsyncFunction(
    "document",
    "window",
    "fetch",
    "history",
    "setInterval",
    "URLSearchParams",
    appSource,
  );
  return (document, window, fetch, history, setInterval = () => 1) =>
    runApp(document, window, fetch, history, setInterval, URLSearchParams);
}

function buildDefaultFetchResponses(overrides) {
  return new Map([
    ["/api/health", { repository: "owner/repo" }],
    ["/api/overview", { data: {} }],
    ["/api/maintenance", overrides.maintenanceData !== undefined ? { data: overrides.maintenanceData } : { data: {} }],
    ["/api/episodes", { data: {} }],
    ["/api/memories/filters", { data: {} }],
  ]);
}

export function createDefaultFetch(overrides = {}) {
  const responses = buildDefaultFetchResponses(overrides);
  return async (requestPath) => {
    if (responses.has(requestPath)) {
      return createResponse(responses.get(requestPath));
    }
    if (requestPath.startsWith("/api/memories?")) {
      return createResponse({ data: { rows: [] } });
    }
    if (overrides.extra) {
      const result = await overrides.extra(requestPath);
      if (result !== undefined) {
        return result;
      }
    }
    throw new Error(`Unexpected fetch path: ${requestPath}`);
  };
}
