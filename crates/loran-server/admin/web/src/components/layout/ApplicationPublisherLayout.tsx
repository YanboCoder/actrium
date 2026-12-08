import type { ReactNode } from "react";
import { NavLink } from "react-router-dom";
import { cn } from "../../lib/utils";
import { ServicePageLayout } from "./ServicePageLayout";

const sections = [
  { to: "/admin/apps", label: "Applications" },
  { to: "/admin/apps/templates", label: "Application Templates" },
];

export function ApplicationPublisherLayout({ description, headerActions, children }: {
  description: string;
  headerActions: ReactNode;
  children: ReactNode;
}) {
  return (
    <ServicePageLayout title="Application Publisher" description={description} headerActions={headerActions}>
      <nav aria-label="Application Publisher sections" className="flex flex-wrap gap-x-5 border-b border-gray-200">
        {sections.map(({ to, label }) => (
          <NavLink
            key={to}
            to={to}
            end
            className={({ isActive }) => cn(
              "inline-flex min-h-9 items-center border-b-2 px-1 text-sm font-medium",
              isActive ? "border-blue-600 text-blue-700" : "border-transparent text-gray-600 hover:text-gray-900",
            )}
          >
            {label}
          </NavLink>
        ))}
      </nav>
      {children}
    </ServicePageLayout>
  );
}
