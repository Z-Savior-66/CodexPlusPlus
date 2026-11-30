(() => {
  const installed = globalThis.__codexPlusSyncNativeFileChangeHints;
  if (typeof installed === "function") return installed;

  // 该实验会裁掉原生变更提示所需的完整差异。只在当前客户端还读得到它时覆盖。
  const gateName = "codex-cot-turn-refactor";
  const options = { disableExposureLog: true };
  const patches = new Map();
  const incompatible = new WeakSet();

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
    const active = enabled === true ? clients() : new Set();
    for (const [client, patch] of patches) {
      if (!active.has(client) || client.overrideAdapter !== patch.adapter) restore(client, patch);
    }
    for (const client of active) {
      if (patches.has(client) || incompatible.has(client) || client.loadingStatus !== "Ready") continue;
      if (typeof client._setStatus !== "function" || typeof client.getFeatureGate !== "function" || !("overrideAdapter" in client)) continue;
      let patch;
      try {
        const native = client.getFeatureGate(gateName, options);
        if (native?.name !== gateName || native.value !== true) continue;
        const previous = client.overrideAdapter;
        const adapter = new Proxy(Object.create(null), {
          get(_, key) {
            if (key === "getGateOverride") return (gate, ...args) => {
              const original = previous?.getGateOverride?.(gate, ...args);
              if (gate?.name !== gateName || patches.get(client)?.adapter !== adapter) return original;
              const current = original ?? gate;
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
        const effective = client.getFeatureGate(gateName, options);
        if (effective?.value === false && effective.details?.reason === "LocalOverride") continue;
      } catch {}
      if (patch) {
        incompatible.add(client);
        if (patches.has(client) || client.overrideAdapter === patch.adapter) restore(client, patch);
      }
    }
  }

  globalThis.__codexPlusSyncNativeFileChangeHints = sync;
  return sync;
})()
