export function provider() {
    const listeners = new Map();
    return {
        async request({ method, params }) {
            if (method === "eth_getBalance" && params[0] === "0x" + "00".repeat(20) && params[1] === "latest") {
                return "0x10000000000000001";
            }
            throw { code: 4001, message: "user rejected", data: { method } };
        },
        on(name, callback) {
            const group = listeners.get(name) || new Set();
            group.add(callback);
            listeners.set(name, group);
        },
        removeListener(name, callback) {
            if (!listeners.get(name)?.delete(callback)) throw new Error("unregistered callback");
        },
        emit(name, value) {
            for (const callback of listeners.get(name) || []) callback(value);
        },
        count() {
            return [...listeners.values()].reduce((total, group) => total + group.size, 0);
        },
    };
}

export function changeChain(provider) {
    provider.emit("chainChanged", "0x539");
}

export function listenerCount(provider) {
    return provider.count();
}
