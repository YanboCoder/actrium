const BASE = "/admin/api";
const TOKEN_KEY = "loran_admin_token";

async function apiResponse(
  path: string,
  options: RequestInit = {},
): Promise<Response> {
  const token = localStorage.getItem(TOKEN_KEY);
  const headers = new Headers(options.headers);
  if (!headers.has("Content-Type") && !(options.body instanceof FormData)) {
    headers.set("Content-Type", "application/json");
  }
  if (token) {
    headers.set("Authorization", `Bearer ${token}`);
  }

  const res = await fetch(`${BASE}${path}`, { ...options, headers });

  if (res.status === 401) {
    localStorage.removeItem(TOKEN_KEY);
    window.location.href = "/admin/login";
    throw new Error("Unauthorized");
  }

  if (!res.ok) {
    const body = await res.json().catch(() => ({}));
    throw new Error(body.error || body.error_message || res.statusText);
  }

  return res;
}

async function request<T>(path: string, options?: RequestInit): Promise<T> {
  return (await apiResponse(path, options)).json();
}

// Types
export interface LoginResponse {
  token: string;
  expires_in: number;
}

export interface PublicNodeNameResponse {
  name: string;
}

export interface AppConnectionSettings {
  issuer_url: string;
  signaling_urls: string[];
  stun_urls: string[];
  turn_urls: string[];
}

export type AppConnectionOverrides = Partial<AppConnectionSettings>;

export interface AdminCapabilities {
  max_members_per_realm: number;
  realm_writes_enabled: boolean;
  package_verifier_available: boolean;
  superv_managed: boolean;
  provider_id: string | null;
  connection_defaults?: AppConnectionSettings | null;
  wss_relay_url?: string | null;
}

export interface MetricDetail {
  value: number;
  score: number;
}

export interface ServiceStatus {
  name: string;
  type: number;
  is_healthy: boolean;
  active_connections: number;
  total_requests: number;
  failed_requests: number;
  average_latency_ms: number;
  url: string | null;
  port: number | null;
  domain: string | null;
}

export interface NodeInfo {
  success: boolean;
  node_id: string;
  name: string;
  version: string;
  location_tag: string;
  uptime_secs: number;
  power_reserve: number;
  metrics: Record<string, MetricDetail> | null;
  services: ServiceStatus[];
}

export type RealmStatus = "pending" | "active" | "retired";

export interface AppJoinPolicy {
  membership: "invite-only" | "open";
  open_joins_per_minute?: number | null;
  max_members?: number | null;
}

export interface AppInfo {
  display_name?: string | null;
  policy: AppJoinPolicy;
  active_members: number;
  effective_max_members: number;
  admission_writable: boolean;
  app_id: string;
  /** false = suspended by the operator */
  enabled: boolean;
  created_at: number;
  updated_at: number | null;
  expires_at: number;
  status: RealmStatus;
}

export interface AppsResponse {
  success: boolean;
  apps: AppInfo[];
  total_count: number;
}

export interface AppMutationResponse {
  success: boolean;
  error_message: string | null;
  app?: AppInfo | null;
  /** The owner invite of a created app, returned once. */
  owner_invite?: string | null;
  /** RFC 3339. */
  owner_invite_expires_at?: string | null;
}

export interface OwnerInviteResponse {
  success: boolean;
  app_id: string;
  owner_invite: string;
  /** RFC 3339. */
  expires_at: string;
}

/** A member's client: its Realm client key, without the key itself. */
export interface RealmClientInfo {
  key_id: string;
  label: string | null;
  /** RFC 3339. */
  registered_at: string;
  last_used_at: string | null;
  revoked_at: string | null;
}

export interface AppMemberInfo {
  member_id: string;
  role: "owner" | "editor" | "viewer";
  status: "active" | "removed";
  /** RFC 3339. */
  created_at: string;
  removed_at: string | null;
  clients: RealmClientInfo[];
}

export interface AppMembersResponse {
  success: boolean;
  members: AppMemberInfo[];
  /** Open invites, without their secrets. */
  invites: { invite_id: string; role?: string; member_id?: string; created_by: string; expires_at: string }[];
}

export interface ManagementClient { available: boolean; connected: boolean; key_id?: string; member_id?: string }
export interface LocalFront {
  signing_key_id: string;
  allow_rebuild: boolean;
}

export interface AppPackage {
  type: string;
  sha256?: string;
  href: string;
  dependencies?: Record<string, string>;
  local_path?: LocalFront;
}
export interface PackageSelection {primary_package:string; front_package:string; packages:Record<string,AppPackage>}
export interface ApplicationTemplate {
  id: string;
  name: string;
  selection: PackageSelection;
}
export type ApplicationTemplateInput = Omit<ApplicationTemplate, "id">;

export interface PublisherRelease {
  id: number;
  actr_type: string;
  publisher: string;
  runtime: string;
  manifest_sha256: string;
  status: "pending_review" | "approved" | "signed";
  signing_key_id: string;
  signing_available: boolean;
  package_href: string | null;
}
export interface PublishedPackage {
  actr_type: string;
  runtime: string;
  sha256: string;
  href: string;
}
export interface AppPackageState {
  sequence: number;
  selection: PackageSelection;
  previous_selection: PackageSelection | null;
}
export interface AppProfile {
  sequence: number;
  app: { name: string; display_name: string; status: string; application_template_id: string };
  provider: { id: string; signaling?: {url: string}[]; ice?: {urls: string[]}[] };
  issuer?: { url: string; keys?: {id:string;status:string}[] };
  primary_package?: string;
  front_package?: string;
  packages?: Record<string, AppPackage>;
  package?: AppPackage;
}
export type MemberAction =
  | { action: "update_app"; display_name: string }
  | { action: "invite_member"; role: "editor" | "viewer"; days: number }
  | { action: "invite_owner_device"; days: number }
  | { action: "revoke_invite"; invite_id: string }
  | { action: "revoke_client"; key_id: string }
  | { action: "set_role"; member_id: string; role: "editor" | "viewer" }
  | { action: "remove_member" | "transfer_owner"; member_id: string };
export interface ActionResult { invite?: string; invite_id?: string; expires_at?: string }

export interface ResolvedField {
  key: string;
  value_type: string;
  description: string;
  dynamic: boolean;
  reloadable: boolean;
  default_value: string;
  config_file_value: string | null;
  override_value: string | null;
  effective_value: string;
  source: "default" | "config_file" | "override";
  choices?: string[];
}

export interface ConfigFieldDef {
  key: string;
  toml_path: string;
  value_type: string;
  default_value: string;
  dynamic: boolean;
  reloadable: boolean;
  description: string;
  service: string;
}

export interface ConfigOverrideEntry {
  key_path: string;
  value: string;
  updated_at: string;
  updated_by: string;
}

/** Admin-only projection of the running listener configuration. */
export interface ServiceAccess {
  url: string | null;
  listen: string;
  source: string;
  shared?: boolean;
  turn_auth?: "realm" | "static" | "rest";
  issuer_ttl_secs?: number | null;
  renewal_ttl_secs?: number | null;
  relay_identity_max_secs?: number;
  mtls?: boolean;
}

export interface ServiceDetail {
  access: ServiceAccess | null;
  enabled: boolean;
  status: ServiceStatus | null;
  config: Record<string, unknown> | null;
  config_fields?: ResolvedField[];
}

export interface PlatformDetail {
  config: Record<string, unknown>;
  config_fields: ResolvedField[];
}

export interface KeyEntry {
  key_id: number;
  pk_size: number;
  created_at: number;
  retired: boolean;
}

export interface MetricSample {
  ts: number;
  active_conns: number;
  requests: number;
  failed_requests: number;
  latency_p95_ms: number;
}

export interface TimeseriesResponse {
  service_type: number;
  tier: number;
  interval_secs: number;
  samples: MetricSample[];
}

export const api = {
  login: (password: string) =>
    request<LoginResponse>("/auth/login", {
      method: "POST",
      body: JSON.stringify({ password }),
    }),

  getPublicNodeName: async (): Promise<PublicNodeNameResponse> => {
    const fallback = await fetch("/admin/health", {
      headers: { Accept: "application/json" },
    });
    if (fallback.ok) {
      const body = await fallback.json().catch(() => null);
      const name = typeof body?.node === "string"
        ? body.node.trim()
        : "";
      if (name.length > 0) {
        return { name };
      }
    }

    throw new Error("Failed to load node name");
  },

  getNodeInfo: () => request<NodeInfo>("/node"),

  getCapabilities: () => request<AdminCapabilities>("/capabilities"),

  getServices: () =>
    request<{ services: ServiceStatus[] }>("/node/services"),

  listApps: () => request<AppsResponse>("/apps"),

  listApplicationTemplates: () => request<ApplicationTemplate[]>("/application-templates"),
  saveApplicationTemplate: (template: ApplicationTemplateInput, existingId?: string) =>
    request<ApplicationTemplate>(
      existingId ? `/application-templates/${encodeURIComponent(existingId)}` : "/application-templates",
      { method: existingId ? "PUT" : "POST", body: JSON.stringify(template) },
    ),
  deleteApplicationTemplate: (id: string) =>
    request<{ success: boolean }>(`/application-templates/${encodeURIComponent(id)}`, { method: "DELETE" }),
  listPublishedPackages: () => request<PublishedPackage[]>("/published-packages"),
  listPublisherReleases: () => request<PublisherRelease[]>("/publisher-signing-requests"),
  checkPublisherManifest: (manifest: File) =>
    request<string[]>("/publisher-signing-requests/check-manifest", {
      method: "POST", body: manifest, headers: { "Content-Type": "application/toml" },
    }),
  uploadPublisherRelease: (files: FormData) =>
    request<PublisherRelease>("/publisher-signing-requests", { method: "POST", body: files }),
  approvePublisherRelease: (id: number) => request<PublisherRelease>(`/publisher-signing-requests/${id}/approve`, { method: "POST" }),
  signPublisherRelease: (id: number) => request<PublisherRelease>(`/publisher-signing-requests/${id}/sign`, { method: "POST" }),
  downloadReleasePackage: async (id: number) => {
    const response = await apiResponse(`/publisher-signing-requests/${id}/package.actr`);
    const filename = response.headers.get("Content-Disposition")?.match(/filename="([^"]+)"/)?.[1] ?? "package.actr";
    return { filename, blob: await response.blob() };
  },

  /** An app under the Provider domain needs the Service and Front selection of its first App Profile. */
  createApp: (data: {
    app_id?: string;
    policy?: AppJoinPolicy;
    enabled?: boolean;
    display_name?: string;
    template_id?: string;
    connection_overrides?: AppConnectionOverrides;
    primary_package?: string;
    front_package?: string;
    packages?: Record<string, AppPackage>;
  }) =>
    request<AppMutationResponse>("/apps", {
      method: "POST",
      body: JSON.stringify(data),
    }),

  getApp: (appId: string) =>
    request<{ success: boolean; app: AppInfo | null }>(
      `/apps/${encodeURIComponent(appId)}`,
    ),

  /** Set whether the app accepts connections. */
  updateApp: (appId: string, data: { enabled?: boolean; expires_at?: number }) =>
    request<AppMutationResponse>(`/apps/${encodeURIComponent(appId)}`, {
      method: "PUT",
      body: JSON.stringify(data),
    }),

  setAppJoinPolicy: (appId: string, policy: AppJoinPolicy) =>
    request<AppMutationResponse>(`/apps/${encodeURIComponent(appId)}/admission`, {
      method: "PUT",
      body: JSON.stringify(policy),
    }),

  retireApp: (appId: string) =>
    request<AppMutationResponse>(`/apps/${encodeURIComponent(appId)}/retire`, {
      method: "POST",
    }),

  /** A new owner invite (owner recovery); unused earlier ones stop working. */
  issueOwnerInvite: (appId: string) =>
    request<OwnerInviteResponse>(`/apps/${encodeURIComponent(appId)}/owner-invite`, {
      method: "POST",
    }),

  /** Application members, devices and open invites. */
  listAppMembers: (appId: string) =>
    request<AppMembersResponse>(`/apps/${encodeURIComponent(appId)}/members`),

  signedAppRequest: (id:string, signed:string) => request<Record<string,unknown>>(`/apps/${encodeURIComponent(id)}/signed-management`,{method:"POST",body:signed}),
  checkPackages: (selection:PackageSelection) => request<{verified:boolean;count:number}>("/apps/check-selection",{method:"POST",body:JSON.stringify(selection)}),
  getAppPackages: (appId: string) =>
    request<AppPackageState>(`/apps/${encodeURIComponent(appId)}/packages`),
  updateAppPackages: (appId: string, data: {
    selection: PackageSelection;
    operation: { operation_id: string; expected_sequence: number; rollback: boolean };
  }) => request<{ sequence: number; changed?: boolean }>(`/apps/${encodeURIComponent(appId)}/packages`, {
    method: "PUT",
    body: JSON.stringify(data),
  }),
  appProfile: (id: string) => request<{profile: AppProfile | null}>(`/apps/${encodeURIComponent(id)}/profile?optional=true`),
  managementClient: (id: string) => request<ManagementClient>(`/apps/${encodeURIComponent(id)}/management-client`),
  connectManagementClient: (id: string, invite: string) => request<ManagementClient>(`/apps/${encodeURIComponent(id)}/management-client`, {method: "POST", body: JSON.stringify({invite})}),
  memberAction: (id: string, request_id: string, action: MemberAction) => request<ActionResult>(`/apps/${encodeURIComponent(id)}/member-actions`, {method:"POST", body: JSON.stringify({request_id, ...action})}),
  dismissInvitation: (id:string, requestId:string) => request(`/apps/${encodeURIComponent(id)}/operations/${encodeURIComponent(requestId)}/reveal`,{method:"DELETE"}),
  revealInvitation: (id: string, requestId: string) => request<ActionResult>(`/apps/${encodeURIComponent(id)}/operations/${encodeURIComponent(requestId)}/reveal`, {method:"POST"}),
  getConfig: (configType: number, key: string) =>
    request<{
      success: boolean;
      config_value: string | null;
    }>(`/config/${configType}/${key}`),

  updateConfig: (configType: number, key: string, value: string) =>
    request<{ success: boolean; old_value: string | null }>(
      `/config/${configType}/${key}`,
      { method: "PUT", body: JSON.stringify({ config_value: value }) },
    ),

  getConfigFile: () =>
    request<{ content: string; path: string }>("/config-file"),

  saveConfigFile: (content: string) =>
    request<{ saved: boolean; error?: string }>("/config-file", {
      method: "PUT",
      body: JSON.stringify({ content }),
    }),

  reloadNode: () =>
    request<{ accepted: boolean }>("/node/reload", { method: "POST" }),

  restartNode: () =>
    request<{ accepted: boolean; error_message?: string }>("/node/restart", {
      method: "POST",
    }),

  shutdown: (data: {
    graceful?: boolean;
    timeout_secs?: number;
    reason?: string;
  }) =>
    request<{ accepted: boolean }>("/node/shutdown", {
      method: "POST",
      body: JSON.stringify(data),
    }),

  getPlatformDetail: () =>
    request<PlatformDetail>("/platform"),

  getServiceDetail: (name: string) =>
    request<ServiceDetail>(`/services/${name}`),

  getSignerKeys: () =>
    request<{ keys: KeyEntry[]; total_count: number }>("/services/signer/keys"),

  getRegistry: () =>
    request<ConfigFieldDef[]>("/registry"),

  getOverrides: () =>
    request<ConfigOverrideEntry[]>("/config/overrides"),

  setOverride: (key: string, value: string) =>
    request<{ success: boolean }>(`/config/overrides/${encodeURIComponent(key)}`, {
      method: "PUT",
      body: JSON.stringify({ value }),
    }),

  deleteOverride: (key: string) =>
    request<{ success: boolean; deleted: boolean }>(`/config/overrides/${encodeURIComponent(key)}`, {
      method: "DELETE",
    }),

  probePort: (port: number, serviceType?: number) =>
    request<{ reachable: boolean; latency_ms?: number; target?:string; error?: string }>(`/network/probe/${port}${serviceType === undefined ? "" : "?service_type="+serviceType}`),

  getMetricsTimeseries: (serviceType: number, tier: number) =>
    request<TimeseriesResponse>(`/metrics/timeseries?service_type=${serviceType}&tier=${tier}`),
};

// Publisher Registry API types.
export interface PublisherRecord {
  id: number;
  name: string;
  public_key: string;
  key_id: string;
  contact?: string;
  status: 'pending' | 'active' | 'suspended' | 'revoked';
  created_at: number;
  updated_at?: number;
  verified_at?: number;
  suspended_at?: number;
  revoked_at?: number;
  key_expires_at?: number;
}

export interface PublisherKeyHistory {
  id: number;
  publisher_id: number;
  key_id: string;
  public_key: string;
  status: 'retired' | 'revoked';
  created_at: number;
  retired_at: number;
}

// Publisher Registry API functions, mounted under /admin/api/publishers.
export const publisherApi = {
  list: (status?: string) => {
    const params = status ? `?status=${status}` : '';
    return request<PublisherRecord[]>(`/publishers/admin/list${params}`);
  },

  suspend: (id: number) =>
    request<void>(`/publishers/admin/${id}/suspend`, { method: 'POST' }),

  reinstate: (id: number) =>
    request<void>(`/publishers/admin/${id}/reinstate`, { method: 'POST' }),

  delete: (id: number) =>
    request<void>(`/publishers/admin/${id}`, { method: 'DELETE' }),

  listKeys: (publisherId: number) =>
    request<PublisherKeyHistory[]>(`/publishers/admin/${publisherId}/keys`),

  revokeHistoricalKey: (historyId: number) =>
    request<void>(`/publishers/admin/keys/${historyId}/revoke`, { method: 'POST' }),

  revokeActiveKey: (publisherId: number) =>
    request<void>(`/publishers/admin/${publisherId}/keys/active/revoke`, { method: 'POST' }),
};

// Identity re-confirmation: pinned vs served signing keys of a Realm domain
// or a publisher (authority-discovery section 4.4 step 6).
export type IdentityKind = 'realm-domains' | 'publishers';

export interface IdentityKeys {
  sequence: number;
  digest: string;
  keys: { id: string; status: 'active' | 'retired' | 'removed'; fingerprint: string }[];
}

export interface IdentityView {
  pinned: IdentityKeys;
  fetched: IdentityKeys;
  outcome: 'accepted' | 'identity_change' | 'rejected';
  reason?: string;
}

export const identityApi = {
  get: (kind: IdentityKind, name: string) =>
    request<IdentityView>(`/identity/${kind}/${encodeURIComponent(name)}`),

  confirm: (kind: IdentityKind, name: string, digest: string) =>
    request<{ pinned: IdentityKeys }>(`/identity/${kind}/${encodeURIComponent(name)}`, {
      method: 'POST',
      body: JSON.stringify({ digest }),
    }),
};
