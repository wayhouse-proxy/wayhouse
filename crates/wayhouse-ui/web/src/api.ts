// Thin fetch wrappers against wayhouse-ui's own API. Every call includes the
// session cookie (`credentials: "same-origin"`) and nothing else — this
// frontend never holds or sends a bearer token; wayhouse-ui presents those to
// the controller/aggregator itself (docs/10 "The admin GUI").

import type {
    AcmeAccount,
    FeatureFlag,
    FeatureRollup,
    FeatureOverride,
    AcmeGateway,
    AcmeSite,
    FanoutResponse,
    InstallResponse,
    PluginDetail,
    FleetNodePools,
    PluginInstall,
    PluginSecretSlot,
    PluginFetchResult,
    RegistryPluginDetail,
    RegistryPlugins,
    ClusterSecret,
    ProcessFile,
    ProcessList,
    ProcessValue,
    PluginStatus,
    PluginModule,
    PluginRouteOverlay,
    PluginsFilePlan,
    PluginCapabilities,
    RegistryList,
    RegistryRef,
    RegistrySnifferDetail,
    RegistrySniffers,
    RevisionSummary,
    SnifferInfo,
    UpdateCheck,
    ReleaseStatus,
    TunnelAddresses,
    EnrollmentCode,
    MintedEnrollment,
} from "./types";
import type { FleetStats, Range } from "./lib/stats";
import type { NodePage, Resolved, SavedFilter } from "./lib/fleet/nodes";

export class ApiError extends Error {
    status: number;
    /** The parsed JSON error body, for answers that carry more than `error` (a 409's `effective`). */
    body?: any;
    constructor(status: number, message: string, body?: unknown) {
        super(message);
        this.status = status;
        this.body = body;
    }
}

async function request(path: string, init?: RequestInit): Promise<Response> {
    const resp = await fetch(path, { credentials: "same-origin", ...init });
    return resp;
}

export async function requestJson<T>(path: string, init?: RequestInit): Promise<T> {
    const resp = await request(path, init);
    const text = await resp.text();
    if (!resp.ok) {
        let message = text;
        let parsed: unknown;
        try {
            parsed = JSON.parse(text);
            if (typeof (parsed as any)?.error === "string") message = (parsed as any).error;
        } catch {
            // not JSON; use the raw text as-is
        }
        throw new ApiError(resp.status, message || resp.statusText, parsed);
    }
    return text ? (JSON.parse(text) as T) : (undefined as T);
}

async function requestText(path: string, init?: RequestInit): Promise<string> {
    const resp = await request(path, init);
    const text = await resp.text();
    if (!resp.ok) {
        throw new ApiError(resp.status, text || resp.statusText);
    }
    return text;
}

// --- session ---

// wayhouse-ui's POST /ui/login and /ui/logout both return a plain-text "ok" body
// on success (see crates/wayhouse-ui/src/api.rs), not JSON — requestText (not
// requestJson) is required here, or a successful login throws trying to
// JSON.parse("ok").

export async function login(password: string): Promise<void> {
    await requestText("/ui/login", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ password }),
    });
}

export type SsoProvider = { name: string; label: string; login: string };
export type SsoStatus = { enabled: boolean; local: boolean; providers: SsoProvider[] };

/** Which single sign-on buttons the server offers, and whether the password form still applies. */
export async function getSsoStatus(): Promise<SsoStatus> {
    const off: SsoStatus = { enabled: false, local: true, providers: [] };
    try {
        const resp = await request("/ui/oidc/status");
        if (!resp.ok) return off;
        const body = await resp.json();
        // Only this console's own sign-in paths are ever linked to.
        const providers: SsoProvider[] = (Array.isArray(body.providers) ? body.providers : [])
            .filter(
                (p: SsoProvider) =>
                    typeof p?.login === "string" &&
                    typeof p?.label === "string" &&
                    p.login.startsWith("/ui/oidc/") &&
                    !p.login.startsWith("//"),
            )
            .map((p: SsoProvider) => ({
                name: String(p.name ?? ""),
                label: p.label,
                login: p.login,
            }));
        return {
            enabled: body.enabled === true && providers.length > 0,
            local: body.local !== false,
            providers,
        };
    } catch {
        return off;
    }
}

export async function logout(): Promise<void> {
    await requestText("/ui/logout", { method: "POST" });
}

export interface SessionInfo {
    username: string | null;
    role: "viewer" | "operator" | "admin";
}

/** The signed-in session, or null when there is none. An older server that omits the role is treated as admin, as it was before roles were reported. */
export async function getSession(): Promise<SessionInfo | null> {
    const resp = await request("/ui/session");
    if (!resp.ok) return null;
    const body = await resp.json().catch(() => ({}));
    return { username: body.username ?? null, role: body.role ?? "admin" };
}

// --- fleet (proxied to wayhouse-aggregator) ---

export function drainInstance(instance: string): Promise<string> {
    return requestText(`/api/fleet/instances/${encodeURIComponent(instance)}/drain`, {
        method: "POST",
    });
}

export function undrainInstance(instance: string): Promise<string> {
    return requestText(`/api/fleet/instances/${encodeURIComponent(instance)}/undrain`, {
        method: "POST",
    });
}

export function addBackend(pool: string, addr: string): Promise<FanoutResponse> {
    return requestJson(`/api/fleet/pools/${encodeURIComponent(pool)}/backends`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ addr }),
    });
}

export function patchBackend(
    pool: string,
    addr: string,
    state: "enabled" | "draining" | "disabled",
): Promise<FanoutResponse> {
    return requestJson(
        `/api/fleet/pools/${encodeURIComponent(pool)}/backends/${encodeURIComponent(addr)}`,
        {
            method: "PATCH",
            headers: { "content-type": "application/json" },
            body: JSON.stringify({ state }),
        },
    );
}

export function deleteBackend(pool: string, addr: string): Promise<FanoutResponse> {
    return requestJson(
        `/api/fleet/pools/${encodeURIComponent(pool)}/backends/${encodeURIComponent(addr)}`,
        { method: "DELETE" },
    );
}

export function routeHint(srcIp: string, pool: string, ttlSec: number): Promise<FanoutResponse> {
    return requestJson("/api/fleet/route-hint", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ src_ip: srcIp, pool, ttl_sec: ttlSec }),
    });
}

// --- sniffers (proxied to wayhouse-aggregator, fanned out to instances) ---

export function listInstanceSniffers(instance: string): Promise<SnifferInfo[]> {
    return requestJson(`/api/fleet/instances/${encodeURIComponent(instance)}/sniffers`);
}

export function uploadSniffer(name: string, bytes: ArrayBuffer): Promise<FanoutResponse> {
    return requestJson(`/api/fleet/sniffers?name=${encodeURIComponent(name)}`, {
        method: "POST",
        headers: { "content-type": "application/octet-stream" },
        body: bytes,
    });
}

// --- sniffer registries (wayhouse-ui's own routes) ---

export function listRegistries(): Promise<RegistryList> {
    return requestJson("/api/registries");
}

export function addRegistry(url: string, name?: string): Promise<RegistryRef> {
    return requestJson("/api/registries", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(name ? { url, name } : { url }),
    });
}

export function removeRegistry(id: string): Promise<void> {
    return requestJson(`/api/registries/${encodeURIComponent(id)}`, { method: "DELETE" });
}

export function listRegistrySniffers(id: string): Promise<RegistrySniffers> {
    return requestJson(`/api/registries/${encodeURIComponent(id)}/sniffers`);
}

/** One sniffer with every version, fetched when the operator opens it. */
export function getRegistrySniffer(id: string, name: string): Promise<RegistrySnifferDetail> {
    return requestJson(
        `/api/registries/${encodeURIComponent(id)}/sniffers/${encodeURIComponent(name)}`,
    );
}

/**
 * Install onto the fleet. Passing `version` installs exactly the version the
 * operator was shown, even if the index changed since. 200 and 207 are ordinary replies; a 502 whose body
 * carries `results` means no proxy accepted it, which the page shows per
 * instance like any other outcome. Any other error body is thrown.
 */
export async function installFromRegistry(
    id: string,
    name: string,
    version?: string,
): Promise<InstallResponse> {
    const resp = await request(`/api/registries/${encodeURIComponent(id)}/install`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify(version ? { name, version } : { name }),
    });
    const text = await resp.text();
    let body: unknown;
    try {
        body = JSON.parse(text);
    } catch {
        body = undefined;
    }
    const parsed = body as Partial<InstallResponse> & { error?: string };
    if (resp.ok || (resp.status === 502 && Array.isArray(parsed?.results))) {
        return parsed as InstallResponse;
    }
    throw new ApiError(
        resp.status,
        (typeof parsed?.error === "string" ? parsed.error : text) || resp.statusText,
    );
}

export function deleteSniffer(name: string): Promise<FanoutResponse> {
    return requestJson(`/api/fleet/sniffers/${encodeURIComponent(name)}`, {
        method: "DELETE",
    });
}

/** Swaps every instance's `<name>` with its kept previous version. */
export function rollbackSniffer(name: string): Promise<FanoutResponse> {
    return requestJson(`/api/fleet/sniffers/${encodeURIComponent(name)}/rollback`, {
        method: "POST",
    });
}

/** What the signed release feed says; it only reports, nothing is installed. */
export function getRelease(): Promise<ReleaseStatus> {
    return requestJson("/api/release");
}

/** On demand only: refetches every registry and asks each proxy what it runs. */
export function checkUpdates(): Promise<UpdateCheck> {
    return requestJson("/api/registries/updates/check", { method: "POST" });
}

// --- plugins (proxied to wayhouse-controller) ---

export function listPlugins(): Promise<PluginInstall[]> {
    return requestJson("/api/plugins");
}

/** The plugins-file dry run: what the next reconcile would do (admin; 404 when no file is configured). */
export function getPluginsFilePlan(): Promise<PluginsFilePlan> {
    return requestJson("/api/plugins/file/plan");
}

/** The route overlay enabled plugins publish, with the entry ports of their port routes. */
export function listPluginRoutes(): Promise<PluginRouteOverlay> {
    return requestJson("/api/plugin-routes");
}

/** Stores the module on the controller and returns what it declares; nothing is installed yet. */
export function uploadPluginModule(bytes: ArrayBuffer): Promise<PluginModule> {
    return requestJson("/api/plugins/modules", {
        method: "POST",
        headers: { "content-type": "application/octet-stream" },
        body: bytes,
    });
}

export interface InstallRequest {
    name: string;
    sha256: string;
    approved: PluginCapabilities;
    enabled: boolean;
    config?: unknown;
}

export function installPlugin(req: InstallRequest): Promise<PluginInstall> {
    return requestJson("/api/plugins", jsonInit("POST", req));
}

/** What the options resolve to (the set to approve); nothing is installed. */
export function resolvePluginCapabilities(
    req: InstallRequest,
): Promise<{ effective: PluginCapabilities }> {
    return requestJson("/api/plugins", jsonInit("POST", { ...req, dry_run: true }));
}

const jsonInit = (method: string, body: unknown): RequestInit => ({
    method,
    headers: { "content-type": "application/json" },
    body: JSON.stringify(body),
});
const pluginPath = (id: string, suffix = "") => `/api/plugins/${encodeURIComponent(id)}${suffix}`;

export function getPlugin(id: string): Promise<PluginDetail> {
    return requestJson(pluginPath(id));
}

export function getPluginStatus(id: string): Promise<PluginStatus> {
    return requestJson(pluginPath(id, "/status"));
}

/** A 409 means the options move the approved capabilities: `body.approved` and `body.effective` hold both sets. */
export function putPluginConfig(
    id: string,
    config: unknown,
    approved?: PluginCapabilities,
): Promise<PluginInstall> {
    return requestJson(pluginPath(id, "/config"), jsonInit("PUT", { config, approved }));
}

export async function listPluginSecrets(id: string): Promise<PluginSecretSlot[]> {
    return (await requestJson<{ secrets: PluginSecretSlot[] }>(pluginPath(id, "/secrets"))).secrets;
}

/** Write-only: the value goes to the controller and is never read back or kept here. */
export function putPluginSecret(id: string, slot: string, value: string): Promise<void> {
    return requestJson(
        pluginPath(id, `/secrets/${encodeURIComponent(slot)}`),
        jsonInit("PUT", { value }),
    );
}

export function deletePluginSecret(id: string, slot: string): Promise<void> {
    return requestJson(pluginPath(id, `/secrets/${encodeURIComponent(slot)}`), {
        method: "DELETE",
    });
}

/** The bearer token is in this answer only; asking again rotates it. */
export function enablePluginWebhook(id: string): Promise<{ token: string; path: string }> {
    return requestJson(pluginPath(id, "/webhook"), { method: "POST" });
}

export function revokePluginWebhook(id: string): Promise<void> {
    return requestJson(pluginPath(id, "/webhook"), { method: "DELETE" });
}

export function setPluginEnabled(id: string, enabled: boolean): Promise<PluginInstall> {
    return requestJson(`/api/plugins/${encodeURIComponent(id)}/${enabled ? "enable" : "disable"}`, {
        method: "POST",
    });
}

export function deletePlugin(id: string): Promise<void> {
    return requestJson(`/api/plugins/${encodeURIComponent(id)}`, { method: "DELETE" });
}

// --- config (proxied to wayhouse-controller) ---

export interface CurrentConfig {
    text: string;
    revision: string | null;
}

/** The JSON Schema of the configuration, as the controller's binary emits it (`GET /config/schema`). */
export function getConfigSchema(): Promise<Record<string, unknown>> {
    return requestJson("/api/config/schema");
}

export async function getCurrentConfig(): Promise<CurrentConfig> {
    const resp = await request("/api/config");
    const text = await resp.text();
    if (!resp.ok) {
        throw new ApiError(resp.status, text || resp.statusText);
    }
    return { text, revision: resp.headers.get("x-config-revision") };
}

export interface SubmitOptions {
    /** The controller answers 409 if another edit landed since this revision. */
    base?: number;
    /** Visible only to proxies reporting this group until promoted. */
    canaryGroup?: string;
    /** Seconds (10 to 600) the controller waits for a confirmation before it reverts; 0 opts out of the automatic window. */
    confirmWithin?: number;
}

/** Submits a document as a new revision. */
export function submitConfig(
    text: string,
    opts: SubmitOptions = {},
): Promise<{ revision: number }> {
    const q = new URLSearchParams();
    if (opts.base !== undefined) q.set("base", String(opts.base));
    if (opts.canaryGroup) {
        q.set("stage", "canary");
        q.set("group", opts.canaryGroup);
    }
    if (opts.confirmWithin !== undefined) q.set("confirm_within", String(opts.confirmWithin));
    const qs = q.toString();
    return requestJson(`/api/config${qs ? `?${qs}` : ""}`, { method: "POST", body: text });
}

/** A revision on trial: unless confirmed by `deadline_ms` (the controller's clock) the controller re-submits `revert_to`. */
export interface PendingConfig {
    pending: null | {
        revision: number;
        revert_to: number;
        deadline_ms: number;
        reasons: string[];
        remaining_ms: number;
    };
    /** The controller's clock, so every operator's countdown matches. */
    now_ms: number;
    auto_confirm_secs: number;
    risks: { id: string; text: string }[];
}

export function getPendingConfig(): Promise<PendingConfig> {
    return requestJson("/api/config/pending");
}
export function confirmRevision(revision: number): Promise<void> {
    return requestJson(`/api/config/confirm/${revision}`, { method: "POST" });
}
/** Ends the trial of `revision`, the one the operator saw; the controller refuses (409) when another is on trial by now. */
export function revertNow(revision: number): Promise<void> {
    return requestJson(`/api/config/revert?revision=${revision}`, { method: "POST" });
}
export function promoteRevision(revision: number): Promise<void> {
    return requestJson(`/api/config/promote/${revision}`, { method: "POST" });
}

/** Runs a submission's checks and stores nothing: `{ok, schema_version}`, or a 422 whose message names the problem. */
export function validateConfig(text: string): Promise<{ ok: true; schema_version: number }> {
    return requestJson("/api/config/validate", { method: "POST", body: text });
}

export function listRevisions(): Promise<RevisionSummary[]> {
    return requestJson("/api/config/revisions");
}

export function getRevision(revision: number): Promise<string> {
    return requestText(`/api/config/revisions/${revision}`);
}

export function diffRevision(revision: number, against?: number): Promise<string> {
    const q = against !== undefined ? `?against=${against}` : "";
    return requestText(`/api/config/revisions/${revision}/diff${q}`);
}

export function rollbackTo(revision: number): Promise<{ revision: number }> {
    return requestJson(`/api/config/rollback/${revision}`, { method: "POST" });
}

// --- tunnel addresses (proxied to wayhouse-controller) ---

export function getTunnelAddresses(): Promise<TunnelAddresses> {
    return requestJson("/api/tunnel/addresses");
}

/** Frees an owner's address: the controller's registry `DELETE /peers|/proxy-peers/{name}`. */
export function releaseTunnelAddress(
    role: "origin" | "proxy",
    name: string,
): Promise<{ revision: number; released: string | null }> {
    const base = role === "origin" ? "origins" : "proxies";
    return requestJson(`/api/tunnel/${base}/${encodeURIComponent(name)}`, { method: "DELETE" });
}

/** Starts rotating an origin's tunnel key: the controller's `POST /peers/{name}/psk/rotate`. */
export function rotateOriginPsk(
    name: string,
): Promise<{ name: string; active: string; pending: string }> {
    return requestJson(`/api/tunnel/origins/${encodeURIComponent(name)}/psk/rotate`, {
        method: "POST",
    });
}

// --- enrollment codes (proxied to wayhouse-controller; admin-only) ---

export interface MintRequest {
    role: EnrollmentCode["role"];
    name: string;
    ttl_secs: number;
    uses: number;
    parent_url?: string;
    /** Agent, proxy or pool controller codes: the node names a multi-use code covers. */
    name_prefix?: string;
    /** The operator's step-up passphrase (16+ characters): required for proxy, ui and controller codes, and for any code when the console uses the scoped UI token. Typed per mint, sent once, never stored. */
    step_up?: string;
}

/** Mints a one-time code. The answer carries the code; keep it in memory only. */
export function mintEnrollment(req: MintRequest): Promise<MintedEnrollment> {
    return requestJson("/api/enrollments", jsonInit("POST", req));
}

export function listEnrollments(): Promise<{ items: EnrollmentCode[] }> {
    return requestJson("/api/enrollments");
}

export function revokeEnrollment(id: string): Promise<void> {
    return requestJson(`/api/enrollments/${encodeURIComponent(id)}`, { method: "DELETE" });
}

// --- ACME sites and gateways (proxied to wayhouse-controller; writes are admin-only) ---

export function listAcmeSites(): Promise<{ sites: AcmeSite[] }> {
    return requestJson("/api/acme/sites");
}

/** What `PUT /acme/sites/{name}` takes (docs/acme.md); the controller refuses any other field. */
export interface AcmeSiteInput {
    names: string[];
    challenge: "dns-01" | "http-01";
    dns_plugin?: string;
    challenge_zone?: string;
    gateways: string[];
    propagation_timeout_secs?: number;
    enabled: boolean;
}
export function putAcmeSite(name: string, site: AcmeSiteInput): Promise<void> {
    return requestJson(`/api/acme/sites/${encodeURIComponent(name)}`, jsonInit("PUT", site));
}
export function deleteAcmeSite(name: string): Promise<void> {
    return requestJson(`/api/acme/sites/${encodeURIComponent(name)}`, { method: "DELETE" });
}
/** The token in the answer is shown once and is not kept anywhere else. */
export function createAcmeGateway(name: string): Promise<{ name: string; token: string }> {
    return requestJson("/api/acme/gateways", jsonInit("POST", { name }));
}

/** Revokes a gateway: its token answers 401 at once (docs/acme.md). */
export function revokeAcmeGateway(name: string): Promise<void> {
    return requestJson(`/api/acme/gateways/${encodeURIComponent(name)}`, { method: "DELETE" });
}

export function listAcmeGateways(): Promise<{ gateways: AcmeGateway[] }> {
    return requestJson("/api/acme/gateways");
}

export function getAcmeAccount(): Promise<AcmeAccount> {
    return requestJson("/api/acme/account");
}

// --- stored UI data (proxied to wayhouse-controller; docs/ui-data.md) ---

export interface StoredTheme {
    name: string;
    base: "light" | "dark";
    tokens: Record<string, string>;
}
export interface UiDefaults {
    dashboard?: string;
    theme?: string;
}

const json = (body: unknown): RequestInit => ({
    method: "PUT",
    headers: { "Content-Type": "application/json" },
    body: JSON.stringify(body),
});

export async function listThemes(): Promise<StoredTheme[]> {
    return (await requestJson<{ items: StoredTheme[] }>("/api/ui/themes")).items;
}
export function saveTheme(t: StoredTheme): Promise<StoredTheme> {
    return requestJson(`/api/ui/themes/${encodeURIComponent(t.name)}`, json(t));
}
export function deleteTheme(name: string): Promise<void> {
    return requestJson(`/api/ui/themes/${encodeURIComponent(name)}`, { method: "DELETE" });
}
export function getUiDefaults(): Promise<UiDefaults> {
    return requestJson("/api/ui/defaults");
}
export function saveUiDefaults(d: UiDefaults): Promise<UiDefaults> {
    return requestJson("/api/ui/defaults", json(d));
}
/** The stored form layout override as text, or null when none is stored (the shipped default applies). */
export async function getLayoutOverride(): Promise<string | null> {
    try {
        return JSON.stringify(await requestJson<unknown>("/api/ui/layout"), null, 2);
    } catch (e) {
        if (e instanceof ApiError && e.status === 404) return null;
        throw e;
    }
}
export function saveLayoutOverride(text: string): Promise<unknown> {
    return requestJson("/api/ui/layout", {
        method: "PUT",
        headers: { "Content-Type": "application/json" },
        body: text,
    });
}
export function deleteLayoutOverride(): Promise<void> {
    return requestJson("/api/ui/layout", { method: "DELETE" });
}

// --- fleet nodes (paged on the aggregator) ---

/** One node's pools and backend state (`GET /api/fleet/nodes/{instance}/pools`), what the fleet inspector shows. */
export function getNodePools(instance: string): Promise<FleetNodePools> {
    return requestJson(`/api/fleet/nodes/${encodeURIComponent(instance)}/pools`);
}

export async function getFleetNodes(query: string): Promise<NodePage> {
    const p = new URLSearchParams(query);
    p.set("group_by", "region");
    const resp = await request(`/api/fleet/nodes?${p}`);
    const text = await resp.text();
    if (!resp.ok) throw new ApiError(resp.status, text || resp.statusText);
    const page = JSON.parse(text) as NodePage;
    // The controller did not answer, so the list carries declared tags only.
    if (resp.headers.get("x-operator-tags") === "unavailable") page.operatorTagsUnavailable = true;
    return page;
}
/** Replace the operator's tags on one node (an empty set is a DELETE). */
export function setNodeTags(instance: string, tags: Record<string, string>): Promise<void> {
    return requestJson(
        `/api/fleet/nodes/${encodeURIComponent(instance)}/tags`,
        jsonInit("PUT", { tags }),
    );
}
export function clearNodeTags(instance: string): Promise<void> {
    return requestJson(`/api/fleet/nodes/${encodeURIComponent(instance)}/tags`, {
        method: "DELETE",
    });
}
/** The instances a filter selects, so a bulk action can show the count before it runs. */
export function resolveFleetNodes(filter: string): Promise<Resolved> {
    return requestJson(`/api/fleet/nodes/resolve${filter ? `?${filter}` : ""}`, { method: "POST" });
}

export async function listFilters(): Promise<SavedFilter[]> {
    return (await requestJson<{ items: SavedFilter[] }>("/api/ui/filters")).items;
}
export function saveFilter(f: SavedFilter): Promise<SavedFilter> {
    return requestJson(`/api/ui/filters/${encodeURIComponent(f.name)}`, json(f));
}
export function deleteFilter(name: string): Promise<void> {
    return requestJson(`/api/ui/filters/${encodeURIComponent(name)}`, { method: "DELETE" });
}

// --- fleet stats (proxied to wayhouse-aggregator) ---

export function getFleetStats(range: Range): Promise<FleetStats> {
    return requestJson(`/api/fleet/stats?range=${range}`);
}

// --- Feature flags (proxied to wayhouse-controller) ---

/** `flags` are the controller's own; `proxy_flags` show default and override fleet-wide, the config value is the caller's to add. */
export function getFeatures(): Promise<{ flags: FeatureFlag[]; proxy_flags: FeatureFlag[] }> {
    return requestJson("/api/features");
}
export function listFeatureOverrides(): Promise<{ items: FeatureOverride[] }> {
    return requestJson("/api/features/overrides");
}
/** `ttlSecs` is seconds from now; the controller stamps the end time from its own clock. */
export function putFeatureOverride(
    name: string,
    value: boolean,
    reason: string,
    ttlSecs?: number,
): Promise<FeatureOverride> {
    return requestJson(
        `/api/features/overrides/${encodeURIComponent(name)}`,
        jsonInit("PUT", { value, reason, ...(ttlSecs ? { ttl_secs: ttlSecs } : {}) }),
    );
}
/** How each flag stands across the fleet (the aggregator's `GET /fleet/features`). */
export function getFleetFeatures(): Promise<FeatureRollup> {
    return requestJson("/api/fleet/features");
}
export function clearFeatureOverride(name: string): Promise<void> {
    return requestJson(`/api/features/overrides/${encodeURIComponent(name)}`, { method: "DELETE" });
}

/** `GET /api/plugins/secrets/keys`: key ids only. `nodes` is empty on a standalone controller. */
export interface PluginSecretKeys {
    key_ids: string[];
    active: string | null;
    nodes: Record<string, string[] | { error: string }>;
}
export interface RewrapResult {
    rewrapped: number;
    skipped: string[];
    unreadable: string[];
    active_key_id: string | null;
}
export function getPluginSecretKeys(): Promise<PluginSecretKeys> {
    return requestJson("/api/plugins/secrets/keys");
}
/** Step two of a key rotation: every plugin secret is re-sealed under the active key. */
export function rewrapPluginSecrets(): Promise<RewrapResult> {
    return requestJson("/api/plugins/secrets/rewrap", { method: "POST" });
}

/** Step two for the cluster secrets (`{ secret: name }` values). */
export function rewrapClusterSecrets(): Promise<RewrapResult> {
    return requestJson("/api/secrets/rewrap", { method: "POST" });
}
/** Step two for the ACME account key and certificate keys; 404 when the controller runs without ACME. */
export function rewrapAcmeKeys(): Promise<RewrapResult> {
    return requestJson("/api/acme/rewrap", { method: "POST" });
}

export async function listClusterSecrets(): Promise<ClusterSecret[]> {
    return (await requestJson<{ items: ClusterSecret[] }>("/api/secrets")).items;
}

/** Write-only: the value goes to the controller, which seals it; it is never read back or kept here. */
export function putClusterSecret(name: string, value: string): Promise<void> {
    return requestJson(`/api/secrets/${encodeURIComponent(name)}`, jsonInit("PUT", { value }));
}

export function deleteClusterSecret(name: string): Promise<void> {
    return requestJson(`/api/secrets/${encodeURIComponent(name)}`, { method: "DELETE" });
}

export function listPluginRegistries(): Promise<RegistryList> {
    return requestJson("/api/plugin-registries");
}

export function listRegistryPlugins(id: string): Promise<RegistryPlugins> {
    return requestJson(`/api/plugin-registries/${encodeURIComponent(id)}/plugins`);
}

export function getRegistryPlugin(id: string, name: string): Promise<RegistryPluginDetail> {
    return requestJson(
        `/api/plugin-registries/${encodeURIComponent(id)}/plugins/${encodeURIComponent(name)}`,
    );
}

/**
 * Fetches a module into the controller's upload slot (nothing is approved or installed). A module whose signature
 * was not verified answers 409 with `body.needs_confirm`; send `allowUnsigned` once the operator accepted that.
 */
export function fetchRegistryPlugin(
    id: string,
    name: string,
    version: string | undefined,
    allowUnsigned: boolean,
): Promise<PluginFetchResult> {
    return requestJson(
        `/api/plugin-registries/${encodeURIComponent(id)}/fetch`,
        jsonInit("POST", { name, version, allow_unsigned: allowUnsigned }),
    );
}

export function listProcess(): Promise<ProcessList> {
    return requestJson("/api/process");
}

/** A trial: the program restarts with these values and goes back unless the change is confirmed. */
export function applyProcess(
    program: string,
    values: Record<string, ProcessValue>,
    rev: number,
): Promise<ProcessFile> {
    return requestJson(
        `/api/process/${encodeURIComponent(program)}`,
        jsonInit("PUT", { values, rev }),
    );
}

/** `rev` is the revision the page showed: a stale click is refused instead of settling another trial. */
export function confirmProcess(program: string, rev: number): Promise<ProcessFile> {
    return requestJson(
        `/api/process/${encodeURIComponent(program)}/confirm`,
        jsonInit("POST", { rev }),
    );
}

export function undoProcess(program: string, rev: number): Promise<ProcessFile> {
    return requestJson(
        `/api/process/${encodeURIComponent(program)}/undo`,
        jsonInit("POST", { rev }),
    );
}

/** `GET /api/web/sync`: what `wayhouse-web-sync` reports about itself, through the UI backend's `--web-sync-url`. */
export type WebSyncStatus =
    | { configured: false }
    | { configured: true; reachable: false; error: string }
    | {
          configured: true;
          reachable: true;
          last_ok_age_secs: number | null;
          loads: number;
          rejects: number;
          errors: { read: number; render: number; send: number };
      };
export function getWebSyncStatus(): Promise<WebSyncStatus> {
    return requestJson("/api/web/sync");
}
