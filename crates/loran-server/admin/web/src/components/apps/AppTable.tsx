import type { AppInfo } from "../../lib/api";
import { ManagementStatus, ManagementTable, managementCard, managementCell, managementRow } from "../ui/ManagementControls";

export function appAccessStatus(app: AppInfo) {
  if (app.status === "retired") return "Retired";
  if (app.status === "pending") return "Pending";
  return app.enabled ? "Enabled" : "Paused";
}

export function AppTable({ apps, onOpen }: { apps: AppInfo[]; onOpen: (id: string) => void }) {
  if (!apps.length)
    return <p className={managementCard + " p-6 text-sm text-gray-500"}>No applications yet.</p>;
  const tones = { Enabled: "success", Paused: "warning", Pending: "info", Retired: "neutral" } as const;
  return (
    <div className={"overflow-hidden " + managementCard}>
      <ManagementTable label="Applications" columns={["Application", "App ID", "Access", "Join policy", "Members", "Created"]}>
        {apps.map((app) => {
          const status = appAccessStatus(app);
          return (
            <tr key={app.app_id} className={managementRow}>
              <td className={managementCell}>
                <button type="button" onClick={() => onOpen(app.app_id)} className="flex min-h-9 items-center whitespace-nowrap text-left font-medium text-blue-700 hover:underline">
                  {app.display_name || app.app_id}
                </button>
              </td>
              <td className={managementCell + " font-mono text-xs"}>{app.app_id}</td>
              <td className={managementCell}><ManagementStatus tone={tones[status]}>{status}</ManagementStatus></td>
              <td className={managementCell + " whitespace-nowrap"}>{app.policy.membership === "open" ? "Open" : "Invitation required"}</td>
              <td className={managementCell + " whitespace-nowrap tabular-nums"}>{app.active_members} / {app.effective_max_members}</td>
              <td className={managementCell}>{new Date(app.created_at * 1000).toLocaleDateString()}</td>
            </tr>
          );
        })}
      </ManagementTable>
    </div>
  );
}
