import { useEffect, useState, type FormEvent } from "react";
import { ServicePageLayout } from "../components/layout/ServicePageLayout";
import { emptyPackageSelection, PackageSelectionFields, parseSelection } from "../components/realms/PackageSelectionFields";
import { ConfirmModal } from "../components/ui/ConfirmModal";
import { ManagementDialog } from "../components/ui/ManagementDialog";
import { ManagementTable, managementButton, managementCard, managementCell, managementRow } from "../components/ui/ManagementControls";
import { api, type ApplicationTemplate } from "../lib/api";

const field = "rounded-lg border border-gray-300 px-3 py-2 text-sm";

function readTemplate(source: string): ApplicationTemplate {
  let value: unknown;
  try {
    value = JSON.parse(source);
  } catch {
    throw Error("Application template is not valid JSON.");
  }
  if (!value || typeof value !== "object" || Array.isArray(value)) {
    throw Error("Application template must be an object.");
  }
  const { id, name, selection } = value as Record<string, unknown>;
  if (typeof id !== "string" || typeof name !== "string" || Object.keys(value).length !== 3) {
    throw Error("Application template needs id, name, and selection fields.");
  }
  const parsed = parseSelection(JSON.stringify(selection ?? null));
  if (parsed.error !== null) throw Error(parsed.error);
  return { id, name, selection: parsed.selection };
}

function TemplateEditor({ existing, onClose, onSaved }: {
  existing: ApplicationTemplate | null;
  onClose: () => void;
  onSaved: (template: ApplicationTemplate) => void;
}) {
  const [id, setId] = useState(existing?.id ?? "");
  const [name, setName] = useState(existing?.name ?? "");
  const [selection, setSelection] = useState(existing?.selection ?? emptyPackageSelection);
  const [editingJson, setEditingJson] = useState(false);
  const [source, setSource] = useState("");
  const [error, setError] = useState("");
  const [saving, setSaving] = useState(false);
  const title = existing ? "Edit template" : "Create template";

  function setMode(next: boolean) {
    if (next === editingJson) return;
    setError("");
    if (next) {
      setSource(JSON.stringify({ id, name, selection }, null, 2));
    } else {
      try {
        const parsed = readTemplate(source);
        if (existing && existing.id !== parsed.id) throw Error("Template ID cannot be changed.");
        setId(parsed.id);
        setName(parsed.name);
        setSelection(parsed.selection);
      } catch (err) {
        setError((err as Error).message);
        return;
      }
    }
    setEditingJson(next);
  }

  async function save(event: FormEvent) {
    event.preventDefault();
    setError("");
    setSaving(true);
    try {
      const template = readTemplate(editingJson ? source : JSON.stringify({ id, name, selection }));
      if (existing && existing.id !== template.id) throw Error("Template ID cannot be changed.");
      onSaved(await api.saveApplicationTemplate(template, existing?.id));
    } catch (err) {
      setError((err as Error).message);
    } finally {
      setSaving(false);
    }
  }

  return (
    <ManagementDialog title={title} busy={saving} onClose={onClose}>
      <div role="group" aria-label="Template editor mode" className="mb-4 flex gap-2">
        <button type="button" aria-pressed={!editingJson} disabled={saving} className={editingJson ? managementButton.secondary : managementButton.primary} onClick={() => setMode(false)}>Form</button>
        <button type="button" aria-pressed={editingJson} disabled={saving} className={editingJson ? managementButton.primary : managementButton.secondary} onClick={() => setMode(true)}>JSON</button>
      </div>
      <form onSubmit={save} className="space-y-4">
        <fieldset disabled={saving} className="grid gap-3">
          {editingJson ? (
            <label className="grid gap-1 text-sm font-medium text-gray-700">
              Application template JSON
              <textarea rows={16} aria-invalid={Boolean(error)} className={field + " font-mono"} value={source} onChange={(event) => setSource(event.target.value)} required spellCheck={false} />
            </label>
          ) : (
            <>
              <label className="grid gap-1 text-sm font-medium text-gray-700">
                Template ID
                <input value={id} readOnly={Boolean(existing)} className={field + " font-mono"} pattern="[A-Za-z0-9][A-Za-z0-9._\\-]{0,63}" required onChange={(event) => setId(event.target.value)} />
              </label>
              <label className="grid gap-1 text-sm font-medium text-gray-700">
                Template name
                <input value={name} className={field} required onChange={(event) => setName(event.target.value)} />
              </label>
              <PackageSelectionFields selection={selection} setSelection={setSelection} required disabled={saving} />
            </>
          )}
        </fieldset>
        {error && <p role="alert" className="text-sm text-red-700">{error}</p>}
        <div className="flex justify-end gap-2">
          <button type="button" className={managementButton.secondary} onClick={onClose} disabled={saving}>Cancel</button>
          <button className={managementButton.primary} disabled={saving} type="submit">{saving ? "Saving..." : "Save template"}</button>
        </div>
      </form>
    </ManagementDialog>
  );
}

export function ApplicationTemplates() {
  const [templates, setTemplates] = useState<ApplicationTemplate[] | null>(null);
  const [canWrite, setCanWrite] = useState(false);
  const [error, setError] = useState("");
  const [editing, setEditing] = useState<ApplicationTemplate | null | undefined>();
  const [deleting, setDeleting] = useState<ApplicationTemplate | null>(null);
  const [removing, setRemoving] = useState(false);

  useEffect(() => {
    let active = true;
    Promise.all([api.listApplicationTemplates(), api.getCapabilities()]).then(([items, caps]) => {
      if (!active) return;
      setTemplates(items);
      setCanWrite(caps.realm_writes_enabled);
    }).catch((err) => { if (active) setError(err.message); });
    return () => { active = false; };
  }, []);

  function saved(template: ApplicationTemplate) {
    setTemplates((items) => [...(items ?? []).filter((item) => item.id !== template.id), template]
      .sort((a, b) => a.name.localeCompare(b.name) || a.id.localeCompare(b.id)));
    setEditing(undefined);
  }

  async function remove() {
    if (!deleting) return;
    setRemoving(true);
    setError("");
    try {
      await api.deleteApplicationTemplate(deleting.id);
      setTemplates((items) => items?.filter((item) => item.id !== deleting.id) ?? null);
    } catch (err) {
      setError((err as Error).message);
    } finally {
      setRemoving(false);
      setDeleting(null);
    }
  }

  return (
    <ServicePageLayout
      title="Application Templates"
      description="Reusable package combinations for creating apps."
      headerActions={<button className={managementButton.primary} disabled={!canWrite} onClick={() => setEditing(null)} type="button">Create template</button>}
    >
      {error && <p role="alert" className="text-sm text-red-700">{error}</p>}
      {templates && (
        <div className={managementCard + " overflow-hidden"}>
          <ManagementTable label="Application Templates" columns={["Template", "Service packages", "Front package", "Actions"]}>
            {templates.map((item) => (
              <tr key={item.id} className={managementRow}>
                <td className={managementCell}>
                  <span className="font-medium text-gray-900">{item.name}</span>
                  <code className="block text-xs text-gray-500">{item.id}</code>
                </td>
                <td className={managementCell}>
                  {Object.entries(item.selection.packages).filter(([ref]) => ref !== item.selection.front_package).map(([ref, pkg]) => (
                    <code key={ref} className="block break-all text-xs">{pkg.type}</code>
                  ))}
                </td>
                <td className={managementCell}><code className="break-all text-xs">{item.selection.packages[item.selection.front_package].type}</code></td>
                <td className={managementCell}>
                  <div className="flex flex-wrap gap-2">
                    <button type="button" className={managementButton.secondary} onClick={() => setEditing(item)} disabled={!canWrite}>Edit</button>
                    <button type="button" className={managementButton.danger} onClick={() => setDeleting(item)} disabled={!canWrite}>Delete</button>
                  </div>
                </td>
              </tr>
            ))}
            {templates.length === 0 && <tr><td colSpan={4} className={managementCell + " text-gray-500"}>No application templates yet.</td></tr>}
          </ManagementTable>
        </div>
      )}
      {editing !== undefined && <TemplateEditor existing={editing} onClose={() => setEditing(undefined)} onSaved={saved} />}
      <ConfirmModal
        isOpen={Boolean(deleting)}
        title="Delete template"
        message={<>Delete <strong>{deleting?.name}</strong> from Application Templates?</>}
        confirmLabel="Delete template"
        isDestructive
        loading={removing}
        onConfirm={() => void remove()}
        onCancel={() => setDeleting(null)}
      />
    </ServicePageLayout>
  );
}
