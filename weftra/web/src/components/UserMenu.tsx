import { useQueryClient } from "@tanstack/react-query";
import { useState } from "react";
import { Link, useNavigate } from "react-router-dom";
import { useAuth } from "../store/authStore";
import { errText, useUi } from "../store/uiStore";

/** Current user, links to account settings / admin, and logout (hidden in auto-login mode). */
export default function UserMenu() {
  const user = useAuth((s) => s.user);
  const autoLogin = useAuth((s) => !!s.config.auto_login);
  const logout = useAuth((s) => s.logout);
  const toast = useUi((s) => s.toast);
  const qc = useQueryClient();
  const nav = useNavigate();
  const [open, setOpen] = useState(false);
  if (!user) return null;
  return (
    <div className="user-menu">
      <button className="user-chip" onClick={() => setOpen(!open)} aria-expanded={open} aria-haspopup="menu">
        <span className="avatar" aria-hidden>
          {user.username.slice(0, 1).toUpperCase()}
        </span>
        <span>{user.username}</span>
      </button>
      {open && (
        <div className="menu" role="menu" onClick={() => setOpen(false)}>
          <Link role="menuitem" to="/settings/account">
            Account
          </Link>
          <Link role="menuitem" to="/settings/api-keys">
            API keys
          </Link>
          {user.is_superuser && (
            <Link role="menuitem" to="/admin">
              Users (admin)
            </Link>
          )}
          {!autoLogin && (
            <button
              role="menuitem"
              className="link-btn"
              onClick={async () => {
                try {
                  await logout();
                } catch (e) {
                  toast("error", errText(e));
                }
                qc.clear();
                nav("/");
              }}
            >
              Log out
            </button>
          )}
        </div>
      )}
    </div>
  );
}
