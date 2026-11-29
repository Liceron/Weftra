import { useState } from "react";
import { signUp } from "../lib/api";
import { useAuth } from "../store/authStore";
import { errText } from "../store/uiStore";

/** Login form (and sign-up when the server allows public registration). */
export default function LoginPage() {
  const login = useAuth((s) => s.login);
  const signupOpen = useAuth((s) => !!s.config.enable_signup);
  const [mode, setMode] = useState<"login" | "signup">("login");
  const [username, setUsername] = useState("");
  const [password, setPassword] = useState("");
  const [confirm, setConfirm] = useState("");
  const [error, setError] = useState<string | null>(null);
  const [notice, setNotice] = useState<string | null>(null);
  const [busy, setBusy] = useState(false);

  const submit = async (e: React.FormEvent) => {
    e.preventDefault();
    setError(null);
    setNotice(null);
    if (!username.trim() || !password) return;
    setBusy(true);
    try {
      if (mode === "signup") {
        if (password !== confirm) {
          setError("The passwords do not match");
          return;
        }
        const u = await signUp(username.trim(), password);
        if (!u.is_active) {
          setNotice("Account created. An administrator has to activate it before you can sign in.");
          setMode("login");
          setPassword("");
          setConfirm("");
          return;
        }
      }
      await login(username.trim(), password);
    } catch (err) {
      setError(errText(err));
    } finally {
      setBusy(false);
    }
  };

  return (
    <div className="login-page">
      <form className="login-card" onSubmit={submit}>
        <h1>Weftra</h1>
        <h2>{mode === "login" ? "Sign in" : "Create an account"}</h2>
        <label>
          Username
          <input autoFocus autoComplete="username" value={username} onChange={(e) => setUsername(e.target.value)} />
        </label>
        <label>
          Password
          <input type="password" autoComplete={mode === "login" ? "current-password" : "new-password"} value={password} onChange={(e) => setPassword(e.target.value)} />
        </label>
        {mode === "signup" && (
          <label>
            Confirm password
            <input type="password" autoComplete="new-password" value={confirm} onChange={(e) => setConfirm(e.target.value)} />
          </label>
        )}
        {error && (
          <p className="error" role="alert">
            {error}
          </p>
        )}
        {notice && <p className="notice">{notice}</p>}
        <button className="btn primary" disabled={busy || !username.trim() || !password}>
          {busy ? "Please wait..." : mode === "login" ? "Sign in" : "Sign up"}
        </button>
        {signupOpen && (
          <button
            type="button"
            className="link-btn"
            onClick={() => {
              setMode(mode === "login" ? "signup" : "login");
              setError(null);
            }}
          >
            {mode === "login" ? "No account? Sign up" : "Already have an account? Sign in"}
          </button>
        )}
      </form>
    </div>
  );
}
