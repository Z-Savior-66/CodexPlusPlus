(() => {
  const installed = globalThis.__codexPlusSyncNativeFileChangeHints;
  if (typeof installed === "function") {
    if (installed.version === 2) return installed;
    installed(false);
  }

  // 26.1218 的会话订阅、输入框统计和回复卡片共用数字开关；旧版按名称读取。
  const gateNames = ["3902577560", "codex-cot-turn-refactor"];
  const options = { disableExposureLog: true };
  const patches = new Map();
  const incompatible = new WeakSet();
  let timeline = null;
  let subscription = null;
  let pending = false;
  const inspected = new WeakSet();

  // 复用当前文档已初始化的会话模块。Rspack 的入口在末尾，聊天分块可能稍后才就绪。
  async function findTimeline() {
    const { document } = globalThis;
    if (document.readyState === "loading") {
      await new Promise(resolve => document.addEventListener("DOMContentLoaded", resolve, { once: true }));
      if (!sync.enabled) return;
    }
    for (const { src, type } of Array.from(document.scripts).reverse()) {
      if (type !== "module" || !/^app:\/\/-\/assets\/\d+\.[a-f\d]+\.js$/.test(src)) continue;
      let runtime;
      try { runtime = (await import(src)).__webpack_require__; } catch { continue; }
      if (!runtime?.c || !runtime.m) continue;
      for (const id of Object.keys(runtime.c)) {
        const factory = runtime.m[id];
        if (typeof factory !== "function" || inspected.has(factory)) continue;
        const api = runtime.c[id]?.exports;
        if (!api || runtime.c[id].loaded === false) continue;
        if (!Object.hasOwn(api, "Q") || !Object.hasOwn(api, "q")) {
          inspected.add(factory);
          continue;
        }
        const source = Function.prototype.toString.call(factory);
        if (!source.includes("itemDetailReaders") || !source.includes("setItemDetailsOpen")
            || !source.includes("turnEntityKeys")) {
          inspected.add(factory);
          continue;
        }
        // 只在四个订阅接口都就绪时接入，分块初始化未完成时留给下一次同步。
        const { q: turns, A: metadata, L: items, Q: details } = api;
        if ([turns, metadata, items, details].every(atom => typeof atom?.resolve === "function")) {
          return { turns, metadata, items, details };
        }
      }
      break;
    }
  }

  // 独立开关在增强功能关闭时也可用，从当前输入框取配套的会话和作用域。
  function currentConversation() {
    for (const node of globalThis.document.querySelectorAll("[data-codex-composer-root]")) {
      if (node.closest("[data-app-shell-active-page=false]")) continue;
      const key = Object.getOwnPropertyNames(node).find(name => name.startsWith("__reactFiber$"));
      let threadId, hostId, scope;
      let fiber = key && node[key];
      for (let depth = 0; fiber && depth < 128; depth++, fiber = fiber.return) {
        const props = fiber.memoizedProps;
        if (!threadId && props?.conversationId && props.hostId) {
          threadId = props.conversationId;
          hostId = props.hostId;
        }
        let hook = fiber.memoizedState;
        for (let i = 0; !scope && hook && i < 96; i++, hook = hook.next) {
          const value = hook.memoizedState;
          const candidate = Array.isArray(value) ? value[0] : value?.current ?? value;
          if (candidate?.scope?.__scopeBrand === "AppScope" && typeof candidate.watch === "function") scope = candidate;
        }
        if (scope && threadId) return { scope, threadId, hostId };
      }
    }
  }

  function syncDetails() {
    const current = sync.enabled && timeline && currentConversation();
    if (subscription) {
      if (current && subscription.scope === current.scope && subscription.threadId === current.threadId
          && subscription.hostId === current.hostId) return;
      const { stop } = subscription;
      subscription = null;
      stop();
    }
    if (!current) return;
    const { scope, hostId, threadId } = current;
    const key = { hostId, threadId };
    const stop = scope.watch(({ get }) => {
      // 折叠的文件默认只有行数摘要，原生统计和审查需要完整差异。
      // 跟随本轮的文件项订阅详情，结束后原生作用域会释放不再读取的条目。
      const turns = get(timeline.turns, key);
      const turn = Array.isArray(turns) && turns.at(-1);
      if (!turn || get(timeline.metadata, turn)?.status !== "inProgress") return;
      for (const { type, itemId } of get(timeline.items, turn) ?? []) {
        if (type === "fileChange" && itemId) get(timeline.details, { ...turn, itemId });
      }
    });
    subscription = { ...current, stop };
  }

  function syncTimeline() {
    if (!sync.enabled || timeline) return syncDetails();
    if (pending || globalThis.location?.protocol !== "app:"
        || globalThis.location.host !== "-" || !globalThis.document?.scripts) return;
    pending = true;
    findTimeline().then(result => {
      timeline = result;
      syncDetails();
    }).catch(() => {}).finally(() => { pending = false; });
  }

  function clients() {
    const root = globalThis.__STATSIG__;
    if (!root || typeof root !== "object") return new Set();
    const candidates = [root.firstInstance, ...Object.values(root.instances ?? {})];
    try { candidates.push(root.instance?.()); } catch {}
    return new Set(candidates.filter((client) => client && typeof client === "object"));
  }

  function restore(client, patch) {
    patches.delete(client);
    try {
      if (client.overrideAdapter === patch.adapter) client.overrideAdapter = patch.previous;
      if (client.loadingStatus === "Ready") client._setStatus("Ready");
    } catch {}
  }

  function sync(enabled) {
    sync.enabled = enabled === true;
    try { syncTimeline(); } catch {}
    const active = sync.enabled ? clients() : new Set();
    for (const [client, patch] of patches) {
      if (!active.has(client) || client.overrideAdapter !== patch.adapter) restore(client, patch);
    }
    let status = "pending";
    for (const client of active) {
      if (patches.has(client) || client.loadingStatus !== "Ready") continue;
      if (status === "pending") status = "unsupported";
      if (incompatible.has(client)) continue;
      if (typeof client._setStatus !== "function" || typeof client.getFeatureGate !== "function" || !("overrideAdapter" in client)) continue;
      let patch;
      try {
        const enabledGates = gateNames.filter(name => {
          const gate = client.getFeatureGate(name, options);
          if (gate?.name !== name || gate.details?.reason?.endsWith("Unrecognized")) return false;
          if (gate.value === false) status = "native";
          return gate.value === true;
        });
        if (!enabledGates.length) continue;
        const previous = client.overrideAdapter;
        const adapter = new Proxy(Object.create(null), {
          get(_, key) {
            if (key === "getGateOverride") return (gate, ...args) => {
              const original = previous?.getGateOverride?.(gate, ...args);
              if (!gateNames.includes(gate?.name) || patches.get(client)?.adapter !== adapter) return original;
              const current = original ?? gate;
              if (current.value !== true) return original;
              return { ...current, value: false, details: { ...current.details, reason: "LocalOverride" } };
            };
            const value = previous?.[key];
            return typeof value === "function" ? value.bind(previous) : value;
          },
        });
        patch = { adapter, previous };
        client.overrideAdapter = adapter;
        patches.set(client, patch);
        // 清掉 SDK 缓存并通知聊天界面重读；不支持这个适配器的客户端立即退回原状。
        client._setStatus("Ready");
        if (enabledGates.every(name => {
          const effective = client.getFeatureGate(name, options);
          return effective?.value === false && effective.details?.reason === "LocalOverride";
        })) continue;
      } catch {}
      if (patch) {
        incompatible.add(client);
        if (patches.has(client) || client.overrideAdapter === patch.adapter) restore(client, patch);
      }
    }
    sync.status = !sync.enabled ? "disabled" : patches.size ? "applied" : status;
    return sync.status;
  }

  sync.version = 2;
  globalThis.__codexPlusSyncNativeFileChangeHints = sync;
  return sync;
})()
