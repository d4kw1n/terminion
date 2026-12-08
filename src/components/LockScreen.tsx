import { useEffect, useRef, useState } from "react";

import { Icon } from "./Icon";
import { api } from "../lib/api";
import { useStore } from "../store";

/**
 * Full-window gate shown while the workspace is locked. Nothing is loaded from
 * the database until the password unwraps the encryption key.
 */
export function LockScreen() {
  const unlock = useStore((s) => s.unlock);
  const lock = useStore((s) => s.lock);
  const [password, setPassword] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const inputRef = useRef<HTMLInputElement>(null);

  useEffect(() => {
    inputRef.current?.focus();
  }, []);

  const submit = async () => {
    if (!password || busy) return;
    setBusy(true);
    setError(null);
    const ok = await unlock(password);
    setBusy(false);
    if (!ok) {
      setError("That password is not right.");
      setPassword("");
      inputRef.current?.focus();
    }
  };

  const version = useStore((s) => s.appInfo?.version ?? __APP_VERSION__);

  return (
    <div className="lock-screen">
      <form
        className="lock-card"
        onSubmit={(event) => {
          event.preventDefault();
          void submit();
        }}
      >
        <div className="lock-mark">
          <div className="logo-mark logo-mark--large">
            <span className="logo-prompt">&gt;</span>
            <span className="logo-cursor" />
            <span className="logo-dot" />
          </div>
        </div>
        <h1 className="lock-title">Terminion is locked</h1>
        <p className="lock-sub">
          Enter your app password to decrypt the workspace.
        </p>

        <div className={`lock-field ${error ? "has-error" : ""}`}>
          <Icon name="lock" size={16} />
          <input
            ref={inputRef}
            className="lock-input"
            type="password"
            value={password}
            placeholder="App password"
            autoComplete="current-password"
            spellCheck={false}
            onChange={(event) => {
              setPassword(event.target.value);
              setError(null);
            }}
          />
        </div>
        {error && <div className="lock-error">{error}</div>}

        <button
          className="btn btn-primary lock-submit"
          type="submit"
          disabled={busy || !password}
        >
          {busy ? <Icon name="loader" size={15} className="spin" /> : <Icon name="lock" size={15} />}
          Unlock
        </button>

        <div className="lock-foot">
          <span>Data folder: {lock.dataDir || "—"}</span>
          <button
            type="button"
            className="link-btn"
            onClick={() => void api.openFolder(lock.dataDir).catch(() => {})}
            disabled={!lock.dataDir}
          >
            Open folder
          </button>
          <span className="spacer" />
          <span>v{version}</span>
        </div>
      </form>
    </div>
  );
}
