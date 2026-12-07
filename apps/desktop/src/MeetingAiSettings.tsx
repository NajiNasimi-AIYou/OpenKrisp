import { useEffect, useState } from "react";

import { api, type MeetingInferenceStatus } from "./api";
import { useI18n } from "./i18n";

/**
 * A deliberately narrow settings surface for the native OpenAI credential.
 * The secret stays solely in the password control until it is submitted to
 * the OS keychain; it is never read back into this component.
 */
export function MeetingAiSettings({ onChange }: { onChange: () => void }) {
  const { t } = useI18n();
  const [status, setStatus] = useState<MeetingInferenceStatus | null>(null);
  const [key, setKey] = useState("");
  const [loading, setLoading] = useState(true);
  const [saving, setSaving] = useState(false);
  const [error, setError] = useState(false);

  async function loadStatus() {
    setLoading(true); setError(false);
    try { setStatus(await api.getMeetingInferenceStatus()); }
    catch { setError(true); }
    finally { setLoading(false); }
  }

  useEffect(() => { void loadStatus(); }, []);

  async function save() {
    if (!key || saving) return;
    const submittedKey = key;
    setKey("");
    setSaving(true); setError(false);
    try {
      const next = await api.setMeetingOpenAiKey(submittedKey);
      setStatus(next);
      onChange();
    } catch { setError(true); }
    finally { setKey(""); setSaving(false); }
  }

  async function remove() {
    if (saving) return;
    setSaving(true); setError(false);
    try {
      const next = await api.deleteMeetingOpenAiKey();
      setStatus(next);
      onChange();
    } catch { setError(true); }
    finally { setSaving(false); }
  }

  const available = status?.openAiAvailable === true;
  const configured = status?.openAiKeyConfigured === true;
  return <section className="meeting-ai-settings" aria-labelledby="meeting-ai-settings-title">
    <div className="meeting-ai-settings-heading"><div><h2 id="meeting-ai-settings-title">{t("settings.meetingAi")}</h2><p>{t("settings.meetingAiDescription")}</p></div></div>
    {loading ? <p role="status">{t("settings.meetingAiLoading")}</p> : null}
    {!loading && status?.openAiAvailable === false ? <p className="meeting-ai-settings-local">{t("settings.meetingAiLocalOnly")}</p> : null}
    {available ? <form onSubmit={(event) => { event.preventDefault(); void save(); }}>
      <p className={configured ? "meeting-ai-settings-status is-configured" : "meeting-ai-settings-status"} role="status">{t(configured ? "settings.meetingAiConfigured" : "settings.meetingAiNotConfigured")}</p>
      <label htmlFor="meeting-openai-key">{t("settings.openAiKey")}
        <input id="meeting-openai-key" type="password" autoComplete="off" value={key} disabled={saving} onChange={(event) => setKey(event.target.value)} />
      </label>
      <p className="meeting-ai-settings-note">{t("settings.meetingAiKeyNote")}</p>
      <div className="meeting-ai-settings-actions">
        <button className="secondary" type="submit" disabled={!key || saving}>{t("settings.saveKey")}</button>
        {configured ? <button className="text-button" type="button" disabled={saving} onClick={() => void remove()}>{t("settings.removeKey")}</button> : null}
      </div>
      <p className="meeting-ai-settings-consent">{t("settings.meetingAiConsent")}</p>
    </form> : null}
    {error ? <div className="meeting-ai-settings-error" role="alert"><p>{t("settings.meetingAiError")}</p><button className="text-button" type="button" onClick={() => void loadStatus()}>{t("settings.retry")}</button></div> : null}
  </section>;
}
