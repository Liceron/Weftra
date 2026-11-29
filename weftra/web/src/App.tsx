import { useEffect } from "react";
import { Navigate, Route, Routes, useMatch } from "react-router-dom";
import AdminPage from "./pages/AdminPage";
import EditorPage from "./pages/EditorPage";
import FlowsPage from "./pages/FlowsPage";
import KnowledgePage from "./pages/KnowledgePage";
import LoginPage from "./pages/LoginPage";
import PublicPlaygroundPage from "./pages/PublicPlaygroundPage";
import SettingsPage from "./pages/SettingsPage";
import { useAuth } from "./store/authStore";
import { useUi } from "./store/uiStore";

function Toasts() {
  const toasts = useUi((s) => s.toasts);
  const dismiss = useUi((s) => s.dismiss);
  return (
    <div className="toasts" aria-live="polite">
      {toasts.map((t) => (
        <div key={t.id} className={`toast ${t.kind}`} onClick={() => dismiss(t.id)}>
          {t.text}
        </div>
      ))}
    </div>
  );
}

/** Path of the shareable playground, which needs no session. */
const PUBLIC_PLAYGROUND_ROUTE = "/playground/:flowId";

/**
 * The shareable playground renders without any session. Everything else resolves the session once
 * (auto-login or cookie), then shows either the login screen or the app.
 */
export default function App() {
  const isPublic = useMatch(PUBLIC_PLAYGROUND_ROUTE) !== null;
  const status = useAuth((s) => s.status);
  const bootstrap = useAuth((s) => s.bootstrap);
  useEffect(() => {
    // a visitor of a shared link never triggers auto-login; moving from there into the app resolves the session then
    if (!isPublic && status === "loading") void bootstrap();
  }, [bootstrap, isPublic, status]);
  if (isPublic)
    return (
      <>
        <Routes>
          <Route path={PUBLIC_PLAYGROUND_ROUTE} element={<PublicPlaygroundPage />} />
        </Routes>
        <Toasts />
      </>
    );
  if (status === "loading") return <div className="boot">Loading...</div>;
  return (
    <>
      {status === "anonymous" ? (
        <LoginPage />
      ) : (
        <Routes>
          <Route path="/" element={<FlowsPage />} />
          <Route path="/flow/:id" element={<EditorPage />} />
          <Route path="/settings/:tab?" element={<SettingsPage />} />
          <Route path="/admin" element={<AdminPage />} />
          <Route path="/knowledge" element={<KnowledgePage />} />
          <Route path="*" element={<Navigate to="/" replace />} />
        </Routes>
      )}
      <Toasts />
    </>
  );
}
