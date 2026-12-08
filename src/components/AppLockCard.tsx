import { useState } from "react";

import { Icon } from "./Icon";
import { Modal, Switch } from "./Modal";
import { useStore } from "../store";

type Mode = "set" | "change" | "remove";

const MIN_LENGTH = 8;

/**
 * App-lock controls for the settings page. The workspace database is always
 * SQLCipher-encrypted; this only decides whether the data key is sealed with
 * DPAPI (open straight away) or wrapped with a password (prompt at launch).
 */
export function AppLockCard() {
  const lock = useStore((s) => s.lock);
  const setPassword = useStore((s) => s.setPassword);
  const removePassword = useStore((s) => s.removePassword);
  const changePassword = useStore((s) => s.changePassword);
  const lockNow = useStore((s) => s.lockNow);

  const [mode, setMode] = useState<Mode | null>(null);
  const [current, setCurrent] = useState("");
  const [next, setNext] = useState("");
  const [repeat, setRepeat] = useState("");
  const [busy, setBusy] = useState(false);
  const [error, setError] = useState<string | null>(null);

  const open = (target: Mode) => {
    setMode(target);
    setCurrent("");
    setNext("");
    setRepeat("");
    setError(null);
  };

  const close = () => {
    setMode(null);
    setBusy(false);
    setError(null);
  };

  const submit = async () => {
    if (!mode) return;
    if (mode !== "remove") {
      if (next.length < MIN_LENGTH) {
        setError(`Use at least ${MIN_LENGTH} characters.`);
        return;
      }
      if (next !== repeat) {
        setError("The two passwords do not match.");
        return;
      }
    }
    if (mode !== "set" && !current) {
      setError("Enter your current password.");
      return;
    }
    setBusy(true);
    const ok =
      mode === "set"
        ? await setPassword(next)
        : mode === "change"
          ? await changePassword(current, next)
          : await removePassword(current);
    setBusy(false);
    if (ok) close();
    else setError("That did not work — check the current password.");
  };

  return (
    <>
      <div className="settings-row">
        <div className="settings-row-text">
          <div className="settings-label">App password</div>
          <div className="settings-desc">
            The workspace database is always encrypted with SQLCipher. With a
            password set, Terminion asks for it at launch and cannot open the
            data without it.
          </div>
        </div>
        <div className="settings-control">
          <Switch
            checked={lock.enabled}
            onChange={(value) => open(value ? "set" : "remove")}
            label={lock.enabled ? "On" : "Off"}
          />
        </div>
      </div>

      {lock.enabled && (
        <div className="settings-row">
          <div className="settings-row-text">
            <div className="settings-label">Session</div>
            <div className="settings-desc">
              Lock the workspace now (Ctrl+Shift+L). Open sessions and tunnels are
              closed.
            </div>
          </div>
          <div className="settings-control">
            <button className="btn btn-sm" onClick={() => void lockNow()}>
              <Icon name="lock" size={13} /> Lock now
            </button>
            <button className="btn btn-sm" onClick={() => open("change")}>
              Change password
            </button>
          </div>
        </div>
      )}

      <Modal
        open={mode !== null}
        onClose={close}
        title={
          mode === "set"
            ? "Set an app password"
            : mode === "change"
              ? "Change the app password"
              : "Remove the app password"
        }
        subtitle={
          mode === "remove"
            ? "The workspace stays encrypted, but Terminion will open it automatically again."
            : "There is no recovery if you forget it — keep it somewhere safe."
        }
        width={480}
        footer={
          <>
            <span className="spacer" />
            <button className="btn" onClick={close}>
              Cancel
            </button>
            <button
              className={`btn ${mode === "remove" ? "btn-danger" : "btn-primary"} primary-action`}
              disabled={busy}
              onClick={() => void submit()}
            >
              {busy ? <Icon name="loader" size={14} className="spin" /> : null}
              {mode === "set" ? "Set password" : mode === "change" ? "Change" : "Remove"}
            </button>
          </>
        }
      >
        <div className="form-stack">
          {mode !== "set" && (
            <div className="field">
              <label htmlFor="lock-current">Current password</label>
              <input
                id="lock-current"
                className="input"
                type="password"
                value={current}
                autoComplete="current-password"
                onChange={(event) => setCurrent(event.target.value)}
              />
            </div>
          )}
          {mode !== "remove" && (
            <>
              <div className="field">
                <label htmlFor="lock-next">
                  {mode === "change" ? "New password" : "Password"}
                </label>
                <input
                  id="lock-next"
                  className="input"
                  type="password"
                  value={next}
                  autoComplete="new-password"
                  onChange={(event) => setNext(event.target.value)}
                />
                <span className="hint">At least {MIN_LENGTH} characters.</span>
              </div>
              <div className="field">
                <label htmlFor="lock-repeat">Repeat password</label>
                <input
                  id="lock-repeat"
                  className="input"
                  type="password"
                  value={repeat}
                  autoComplete="new-password"
                  onChange={(event) => setRepeat(event.target.value)}
                />
              </div>
            </>
          )}
          {error && <div className="form-error">{error}</div>}
        </div>
      </Modal>
    </>
  );
}
