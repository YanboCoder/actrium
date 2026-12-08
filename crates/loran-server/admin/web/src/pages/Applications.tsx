import { useCallback, useEffect, useState } from "react";
import { useNavigate } from "react-router-dom";
import { api, type AdminCapabilities, type AppInfo } from "../lib/api";
import { AppTable } from "../components/apps/AppTable";
import { SignedAppRequest } from "../components/apps/SignedAppRequest";
import { AppForm } from "../components/apps/AppForm";
import { ApplicationPublisherLayout } from "../components/layout/ApplicationPublisherLayout";
import { IdentityReview } from "../components/identity/IdentityReview";
import { managementButton } from "../components/ui/ManagementControls";

export function Applications() {
  const navigate = useNavigate();
  const [apps, setApps] = useState<AppInfo[]>([]);
  const [caps, setCaps] = useState<AdminCapabilities | null>(null);
  const [error, setError] = useState("");
  const [showForm, setShowForm] = useState(false);
  const refresh = useCallback(async () => {
    const [list, capabilities] = await Promise.all([api.listApps(), api.getCapabilities()]);
    setApps(list.apps);
    setCaps(capabilities);
    setError("");
  }, []);
  useEffect(() => {
    refresh().catch((e) => setError(e.message));
  }, [refresh]);
  return (
    <ApplicationPublisherLayout
      description="Applications hosted by this node. Each App ID is its full Realm name."
      headerActions={
        <button
          disabled={!caps?.realm_writes_enabled}
          onClick={() => setShowForm(true)}
          className={managementButton.primary}
        >
          Create app
        </button>
      }
    >
      {error && (
        <p role="alert" className="text-red-700">
          {error}
        </p>
      )}
      {caps?.superv_managed && (
        <p className="text-sm text-gray-600">superv manages application changes on this node.</p>
      )}
      {caps && <AppTable apps={apps} onOpen={(id) => navigate("/admin/apps/" + encodeURIComponent(id))} />}
      <SignedAppRequest
        disabled={!caps?.realm_writes_enabled}
        onAccepted={() => void refresh().catch((e) => setError(e.message))}
      />
      <IdentityReview kind="realm-domains" disabled={!caps?.realm_writes_enabled} />
      {showForm && caps?.realm_writes_enabled && (
        <AppForm
          provider={caps.provider_id}
          connectionDefaults={caps.connection_defaults}
          relayUrl={caps.wss_relay_url}
          limit={caps.max_members_per_realm}
          packageVerifierAvailable={caps.package_verifier_available}
          onSubmit={async (data) => {
            const response = await api.createApp(data);
            void refresh().catch((e) => setError(e.message));
            return response;
          }}
          onClose={() => setShowForm(false)}
          onRefresh={() => {
            void refresh().catch((e) => setError(e.message));
          }}
        />
      )}
    </ApplicationPublisherLayout>
  );
}
