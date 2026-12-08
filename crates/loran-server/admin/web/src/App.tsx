import { BrowserRouter, Routes, Route, Navigate } from "react-router-dom";
import { AuthProvider } from "./lib/auth";
import { AppLayout } from "./components/layout/AppLayout";
import { Login } from "./pages/Login";
import { Dashboard } from "./pages/Dashboard";
import { AppDetails } from "./pages/AppDetails";
import { ApplicationTemplates } from "./pages/ApplicationTemplates";
import { Packages } from "./pages/Packages";
import { RelayService } from "./pages/services/RelayService";
import { Applications } from "./pages/Applications";
import { Settings } from "./pages/Settings";
import { ConfigEditor } from "./pages/ConfigEditor";
import { StunService } from "./pages/services/StunService";
import { TurnService } from "./pages/services/TurnService";
import { SignalingService } from "./pages/services/SignalingService";
import { IssuerService } from "./pages/services/IssuerService";
import { SignerService } from "./pages/services/SignerService";
import { PublisherRegistryPage } from "./pages/services/PublisherRegistryPage";
import { Overview2Page } from "./pages/general/Overview2Page";
import { RecordingSection } from "./pages/platform/RecordingSection";
import { NetworkPage } from "./pages/host/NetworkPage";
import { StatusPage } from "./pages/host/StatusPage";
import { AboutPage } from "./pages/About";
import type { ReactNode } from "react";
import { useAuth } from "./lib/auth";

function RequireAuth({ children }: { children: ReactNode }) {
  const { isAuthenticated } = useAuth();
  if (!isAuthenticated) return <Navigate to="/admin/login" replace />;
  return <>{children}</>;
}

export function App() {
  return (
    <BrowserRouter>
      <AuthProvider>
        <Routes>
          <Route path="/admin/login" element={<Login />} />
          <Route
            path="/admin"
            element={
              <RequireAuth>
                <AppLayout />
              </RequireAuth>
            }
          >
            <Route index element={<Dashboard />} />
            <Route path="apps" element={<Applications />} />
            <Route path="apps/templates" element={<ApplicationTemplates />} />
            <Route path="apps/:appId" element={<AppDetails />} />
            <Route path="application-templates" element={<Navigate to="/admin/apps/templates" replace />} />
            <Route path="packages" element={<Packages />} />
            <Route path="services/relay" element={<RelayService />} />
            <Route path="config" element={<ConfigEditor />} />
            <Route path="settings" element={<Settings />} />
            <Route path="general/architecture" element={<Overview2Page />} />
            <Route path="general/recording" element={<RecordingSection />} />
            <Route path="about" element={<AboutPage />} />
            <Route path="host/network" element={<NetworkPage />} />
            <Route path="host/status" element={<StatusPage />} />
            <Route path="services/stun" element={<StunService />} />
            <Route path="services/turn" element={<TurnService />} />
            <Route path="services/signaling" element={<SignalingService />} />
            <Route path="services/issuer" element={<IssuerService />} />
            <Route path="services/signer" element={<SignerService />} />
            <Route path="publishers" element={<PublisherRegistryPage />} />
          </Route>
          <Route path="*" element={<Navigate to="/admin" replace />} />
        </Routes>
      </AuthProvider>
    </BrowserRouter>
  );
}
