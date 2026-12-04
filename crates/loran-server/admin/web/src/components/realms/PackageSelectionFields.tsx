import { useEffect, useState, type Dispatch, type ReactNode, type SetStateAction } from "react";
import { api, type AppPackage, type LocalFront, type PackageSelection, type PublishedPackage } from "../../lib/api";

const emptyPackage = (): AppPackage => ({ href: "", sha256: "", type: "" });
export const emptyPackageSelection = (): PackageSelection => ({
  primary_package: "service",
  front_package: "front",
  packages: { service: emptyPackage(), front: emptyPackage() },
});
const packageFields = ["href", "sha256", "type"] as const;
type PackageField = (typeof packageFields)[number];
const maxPackages = 32;
const packageReference = /^[a-z0-9](?:[a-z0-9-]{0,61}[a-z0-9])?$/;
const publisherKey = "actr-pub-[0-9a-f]{16}";
const validPublisherKey = new RegExp(`^${publisherKey}$`);

export function validLocalFrontPath(path: string): boolean {
  const bytes = new TextEncoder();
  if (path.trim() !== path || /[\\:\p{Cc}]/u.test(path)) return false;
  const filename = path.slice(path.lastIndexOf("/") + 1);
  if (!filename.endsWith(".actr") || filename === ".actr") return false;
  if (!path.startsWith("/")) return !path.includes("/") && bytes.encode(path).length <= 255;
  if (bytes.encode(path).length > 1023 || /[%\u200e\u200f\u202a-\u202e\u2066-\u2069]/u.test(path)) return false;
  if (path.slice(1).split("/").some((part) => !part || part === "." || part === ".." || bytes.encode(part).length > 255)) return false;
  return !/^\/(?:private\/)?(?:bin|dev|etc|library|net|network|proc|root|run|sbin|sys|system|usr|var\/(?:db|root|run))(?:\/|$)/i.test(path);
}

const packagePlaceholders: Record<PackageField, string> = {
  href: "HTTPS download URL",
  sha256: "SHA-256 (64 lowercase hex digits)",
  type: "publisher.example/program@1.0.0",
};

function isObject(value: unknown): value is Record<string, unknown> {
  return value !== null && typeof value === "object" && !Array.isArray(value);
}

const hasOwn = (object: object, key: string) => Object.prototype.hasOwnProperty.call(object, key);

type ParsedSelection =
  | { selection: PackageSelection; error: null }
  | { selection: null; error: string };

export function parseSelection(text: string): ParsedSelection {
  const invalid = (error: string): ParsedSelection => ({ selection: null, error });
  let value: unknown;
  try {
    value = JSON.parse(text);
  } catch {
    return invalid("Package selection is not valid JSON.");
  }
  if (!isObject(value)) return invalid("Package selection must be an object.");
  const { primary_package, front_package, packages } = value;
  if (
    typeof primary_package !== "string" || typeof front_package !== "string" ||
    !isObject(packages) || primary_package === front_package ||
    !hasOwn(packages, primary_package) || !hasOwn(packages, front_package)
  ) {
    return invalid("primary_package and front_package must refer to two distinct package entries.");
  }
  const entries = Object.entries(packages);
  if (entries.length < 2 || entries.length > maxPackages) {
    return invalid("Package selection must contain 2–32 packages.");
  }
  for (const [ref, pkg] of entries) {
    if (!packageReference.test(ref)) return invalid(`Invalid package reference: ${ref}.`);
    if (!isObject(pkg) || typeof pkg.href !== "string" || typeof pkg.type !== "string") {
      return invalid(`Package "${ref}" needs string href and type fields.`);
    }
    const local = pkg.local_path;
    if (local !== undefined) {
      if (ref !== front_package || !isObject(local) || typeof local.allow_rebuild !== "boolean" ||
          typeof local.signing_key_id !== "string" || !validPublisherKey.test(local.signing_key_id) ||
          !isObject(pkg.dependencies) || pkg.dependencies.service !== primary_package) {
        return invalid("Local Front needs a Publisher signing key and a binding to the primary Service.");
      }
      if (!validLocalFrontPath(pkg.href)) return invalid("Enter a safe absolute .actr path or a file name.");
      if (local.allow_rebuild) {
        if (pkg.sha256 !== undefined) return invalid("Omit SHA-256 for a rebuildable local Front.");
      } else if (typeof pkg.sha256 !== "string") {
        return invalid("A fixed local Front needs a SHA-256 digest.");
      }
    } else if (typeof pkg.sha256 !== "string") {
      return invalid(`Package "${ref}" needs a string sha256 field.`);
    }
    if (pkg.dependencies !== undefined) {
      if (!isObject(pkg.dependencies)) return invalid(`Dependencies of "${ref}" must be an object.`);
      for (const [alias, target] of Object.entries(pkg.dependencies)) {
        if (!alias || alias.trim() !== alias || typeof target !== "string" || !hasOwn(packages, target)) {
          return invalid(`Package "${ref}" has an invalid dependency binding for "${alias}".`);
        }
      }
      if (ref === front_package && pkg.dependencies.service !== undefined &&
          pkg.dependencies.service !== primary_package) {
        return invalid("The Front's service dependency must point to the primary Service.");
      }
    }
  }
  // Every editable field was checked above. Keep each whole entry, including
  // dependency bindings and extensions that have no field in the simple form.
  return { selection: { primary_package, front_package, packages: packages as Record<string, AppPackage> }, error: null };
}

function hasDependent(selection: PackageSelection, target: string): boolean {
  return Object.entries(selection.packages).some(([ref, pkg]) =>
    ref !== target && Object.values(pkg.dependencies ?? {}).includes(target),
  );
}

function PublishedPackagePicker({ items, label, onPick }: {
  items: PublishedPackage[];
  label: string;
  onPick: (item: PublishedPackage) => void;
}) {
  const [query, setQuery] = useState("");
  const matching = items.filter((item) => item.actor_type.toLowerCase().includes(query.trim().toLowerCase()));
  const input = "w-full rounded-lg border border-gray-300 px-3 py-2 text-sm";

  if (items.length === 0) return null;
  return (
    <div className="mb-1 grid gap-1">
      <input aria-label={`Search published ${label}s`} placeholder={`Search published ${label}s`} type="search"
        className={input} value={query} onChange={(event) => setQuery(event.target.value)} />
      <select aria-label={`Select published ${label}`} value="" className={input}
        onChange={(event) => {
          const item = matching.find((entry) => entry.sha256 === event.target.value);
          if (item) onPick(item);
        }}>
        <option value="" disabled>{matching.length ? "Select published package" : "No matching packages"}</option>
        {matching.map((item) => <option key={item.sha256} value={item.sha256}>{item.actor_type}</option>)}
      </select>
    </div>
  );
}

function PackageInputs({ pkg, label, prefix, required, onChange, picker, children }: {
  pkg: AppPackage;
  label: string;
  prefix: string;
  required: boolean;
  onChange: (field: PackageField, value: string) => void;
  picker?: ReactNode;
  children?: ReactNode;
}) {
  return (
    <fieldset className="grid gap-1">
      <legend className="text-sm font-medium text-gray-700">{label}</legend>
      {picker}
      {packageFields.filter((field) => field !== "sha256" || !pkg.local_path?.allow_rebuild).map((field) => (
        <input
          key={field}
          type={field === "href" && !pkg.local_path ? "url" : "text"}
          aria-label={prefix + " " + field}
          required={required}
          value={pkg[field] ?? ""}
          pattern={field === "sha256" ? "[0-9a-f]{64}" : undefined}
          placeholder={field === "href" && pkg.local_path ? "/Users/you/project/front.actr" : packagePlaceholders[field]}
          onChange={(event) => onChange(field, field === "href" && pkg.local_path ? event.target.value : event.target.value.trim())}
          className="w-full rounded-lg border border-gray-300 px-3 py-2 text-sm font-mono"
        />
      ))}
      {children}
    </fieldset>
  );
}

export function PackageSelectionFields({ selection, setSelection, required, disabled }: {
  selection: PackageSelection;
  setSelection: Dispatch<SetStateAction<PackageSelection>>;
  required: boolean;
  disabled: boolean;
}) {
  const extraServices = Object.keys(selection.packages).filter(
    (ref) => ref !== selection.primary_package && ref !== selection.front_package,
  );
  const front = selection.packages[selection.front_package];
  const [published, setPublished] = useState<PublishedPackage[]>([]);
  useEffect(() => {
    let active = true;
    api.listPublishedPackages().then((items) => {
      if (active) setPublished(items);
    }).catch(() => {
      // Editing the reference directly is still available.
    });
    return () => { active = false; };
  }, []);
  const servicePackages = published.filter((item) => item.runtime !== "keel.guest/1");
  const frontPackages = published.filter((item) => item.runtime === "keel.guest/1");

  function pickPackage(ref: string, item: PublishedPackage) {
    const { href, sha256, actor_type: type } = item;
    setSelection((current) => ({
      ...current,
      packages: { ...current.packages, [ref]: { ...current.packages[ref], href, sha256, type } },
    }));
  }

  function updatePackage(ref: string, field: PackageField, value: string) {
    setSelection((current) => ({
      ...current,
      packages: { ...current.packages, [ref]: { ...current.packages[ref], [field]: value } },
    }));
  }

  function updateLocalFront(local: LocalFront | undefined) {
    setSelection((current) => {
      const ref = current.front_package;
      const existing = current.packages[ref];
      const next = { ...existing };
      if (Boolean(existing.local_path) !== Boolean(local)) next.href = "";
      if (local) {
        next.local_path = local;
        next.dependencies = { ...next.dependencies, service: current.primary_package };
        if (local.allow_rebuild) delete next.sha256;
        else next.sha256 ??= "";
      } else {
        delete next.local_path;
        next.sha256 ??= "";
      }
      return { ...current, packages: { ...current.packages, [ref]: next } };
    });
  }

  function addService() {
    setSelection((current) => {
      if (Object.keys(current.packages).length >= maxPackages) return current;
      let index = 2;
      while (hasOwn(current.packages, `service-${index}`)) index++;
      return { ...current, packages: { ...current.packages, [`service-${index}`]: emptyPackage() } };
    });
  }

  function removeService(ref: string) {
    setSelection((current) => {
      if (ref === current.primary_package || ref === current.front_package || hasDependent(current, ref)) {
        return current;
      }
      const packages = { ...current.packages };
      delete packages[ref];
      return { ...current, packages };
    });
  }

  return (
    <>
      <PackageInputs
        pkg={selection.packages[selection.primary_package]}
        label="Main Service package"
        prefix="service"
        required={required}
        onChange={(field, value) => updatePackage(selection.primary_package, field, value)}
        picker={<PublishedPackagePicker items={servicePackages} label="Service package" onPick={(item) => pickPackage(selection.primary_package, item)} />}
      />
      {extraServices.map((ref) => {
        const referenced = hasDependent(selection, ref);
        return (
          <PackageInputs
            key={ref}
            pkg={selection.packages[ref]}
            label={`Service package · ${ref}`}
            prefix={`service package ${ref}`}
            required={required}
            onChange={(field, value) => updatePackage(ref, field, value)}
            picker={<PublishedPackagePicker items={servicePackages} label="Service package" onPick={(item) => pickPackage(ref, item)} />}
          >
            <button
              type="button"
              aria-label={`Remove Service package ${ref}`}
              disabled={disabled || referenced}
              className="justify-self-start rounded border px-2 py-1 text-xs disabled:opacity-50"
              onClick={() => removeService(ref)}
            >
              Remove
            </button>
            {referenced && (
              <p className="text-xs text-gray-500">
                Remove references to this package in JSON before deleting it.
              </p>
            )}
          </PackageInputs>
        );
      })}
      <button
        type="button"
        disabled={disabled || Object.keys(selection.packages).length >= maxPackages}
        className="justify-self-start rounded-lg border px-3 py-2 text-sm disabled:opacity-50"
        onClick={addService}
      >
        Add Service package
      </button>
      <PackageInputs
        pkg={front}
        label="Front package"
        prefix="front"
        required={required}
        onChange={(field, value) => updatePackage(selection.front_package, field, value)}
        picker={!front.local_path && <PublishedPackagePicker items={frontPackages} label="Front package" onPick={(item) => pickPackage(selection.front_package, item)} />}
      >
        <label className="grid gap-1 text-sm">
          Front source
          <select
            aria-label="Front source"
            className="rounded-lg border border-gray-300 px-3 py-2"
            value={front.local_path ? "local" : "https"}
            onChange={(event) => updateLocalFront(
              event.target.value === "local" ? { signing_key_id: "", allow_rebuild: false } : undefined,
            )}
          >
            <option value="https">HTTPS release package</option>
            <option value="local">Local .actr file</option>
          </select>
        </label>
        {front.local_path && (
          <>
            <label className="grid gap-1 text-sm">
              Front signing key ID
              <input
                required
                className="rounded-lg border border-gray-300 px-3 py-2 font-mono"
                pattern={publisherKey}
                value={front.local_path.signing_key_id}
                placeholder="actr-pub-0123456789abcdef"
                onChange={(event) => updateLocalFront({
                  ...front.local_path!,
                  signing_key_id: event.target.value.trim(),
                })}
              />
            </label>
            <label className="flex items-center gap-2 text-sm">
              <input
                type="checkbox"
                checked={front.local_path.allow_rebuild}
                onChange={(event) => updateLocalFront({ ...front.local_path!, allow_rebuild: event.target.checked })}
              />
              Allow rebuilds signed by this key
            </label>
            <p className="text-xs text-gray-500">
              The signed Profile includes the path or file name. Actrium requests permission before opening the file.
            </p>
          </>
        )}
      </PackageInputs>
    </>
  );
}
