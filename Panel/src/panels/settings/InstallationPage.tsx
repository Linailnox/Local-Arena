import { useCallback, useEffect, useRef, useState } from "react";
import { ArchiveRestore, CheckCircle2, CircleAlert, CircleX, ClipboardCheck, Copy, Download, FileCheck2, FolderOpen, PackageCheck, PlayCircle, RefreshCw, Stethoscope, Trash2, Wrench } from "lucide-react";
import { useStore } from "../../state/store";
import { useT, type I18nKey } from "../../i18n";
import { useToast } from "../../components/Toast";
import { api, toAppError, type InstallCheckReport, type InstallationSource, type UpstreamInstalledState, type UpstreamProgress, type UpstreamReleaseInfo } from "../../lib/api";

import Segmented from "../../components/Segmented";
import InventoryPluginCard from "../../components/InventoryPluginCard";
import LaPluginBundleCard from "../../components/LaPluginBundleCard";
import UpdateCard, { formatBytes, type UpdateCardStatusKind } from "../../components/UpdateCard";
import { OnlineUpdateSection } from "./OnlineUpdatePage";
import { localizeInstallCheck } from "../../lib/installCheckLocalization";
import Modal from "../../components/Modal";
import { listenAppEvent, openDialog, openExternalPath, openExternalUrl, writeClipboard } from "../../lib/platform";

const SOURCE_KEYS: Record<InstallationSource, I18nKey> = {
  clean: "install.source.clean",
  managed_plus: "install.source.managed_plus",
  legacy_plus: "install.source.legacy_plus",
  upstream: "install.source.upstream",
  mixed_unknown: "install.source.mixed_unknown",
};

const SOURCE_DESC_KEYS: Record<InstallationSource, I18nKey> = {
  clean: "install.sourceDesc.clean",
  managed_plus: "install.sourceDesc.managed_plus",
  legacy_plus: "install.sourceDesc.legacy_plus",
  upstream: "install.sourceDesc.upstream",
  mixed_unknown: "install.sourceDesc.mixed_unknown",
};

type HeroTone = "blue" | "green" | "yellow" | "red";

/// The shared downloader reports a user cancel as an ordinary error; callers that
/// offer a cancel button must tell the two apart.
function isCancellation(error: unknown) {
  return /cancelled/i.test(toAppError(error).detail);
}

export default function InstallationPage() {
  const {
    csgoPath, installation, process, directory, chooseDirectory, verifyInstallation, refreshAll,
    restorePayload, restorePristineCs2, exportDiagnostics, reportError, config, updateConfig,
  } = useStore();
  const t = useT();
  const toast = useToast();
  const [working, setWorking] = useState<string | null>(null);
  const [restored, setRestored] = useState(false);
  const [diagnosticPath, setDiagnosticPath] = useState<string | null>(null);
  const [checks, setChecks] = useState<InstallCheckReport | null>(null);
  const [confirmAction, setConfirmAction] = useState<
    "restore" | "pristine" | "restoreAll" | `uninstall:${string}` | null
  >(null);
  const [releaseInfo, setReleaseInfo] = useState<UpstreamReleaseInfo | null>(null);
  const [upstreamState, setUpstreamState] = useState<UpstreamInstalledState | null>(null);
  const [progress, setProgress] = useState<UpstreamProgress | null>(null);
  const [upstreamWorking, setUpstreamWorking] = useState<string | null>(null);
  const [upstreamError, setUpstreamError] = useState<string | null>(null);
  const [aria2Available, setAria2Available] = useState(false);
  const [checkAllToken, setCheckAllToken] = useState(0);
  const [checkingAll, setCheckingAll] = useState(false);
  const [inventoryUpdateAvailable, setInventoryUpdateAvailable] = useState(false);
  const pendingChecks = useRef<Set<string>>(new Set());
  const damaged = (installation?.missing.length ?? 0) + (installation?.corrupt.length ?? 0);
  const blocked = !!process?.running && (process.matches_selected || !process.path_accessible);
  const progressPct = progress && progress.total_bytes
    ? Math.min(100, Math.round((progress.downloaded_bytes / progress.total_bytes) * 100))
    : 0;
  const directoryCandidates = directory?.candidates ?? [];
  const alternatives = directoryCandidates.filter((path) => path !== directory?.selected);
  const upstreamOutdated = !!releaseInfo?.update_available;
  const upstreamUpToDate = !!upstreamState && !!releaseInfo && !releaseInfo.update_available;
  const upstreamStatus: UpdateCardStatusKind = !upstreamState
    ? "not-installed"
    : !releaseInfo
      ? "not-checked"
      : releaseInfo.update_available
        ? "available"
        : "current";
  const backupInfo = (() => {
    const full = installation?.backup_path;
    if (!full) return null;
    const display = installation?.backup_display ?? full;
    return { full, display };
  })();

  const browse = async () => {
    try {
      const picked = await openDialog({ directory: true, title: "Select game/csgo folder" });
      if (typeof picked === "string") await chooseDirectory(picked);
    } catch (e) {
      reportError(e);
    }
  };

  const source = installation?.source ?? "clean";
  const tone: HeroTone = !installation?.installed
    ? "blue"
    : source === "managed_plus"
      ? (damaged ? "yellow" : "green")
      : source === "mixed_unknown"
        ? "red"
        : source === "legacy_plus" || source === "upstream"
          ? "yellow"
          : "blue";

  const run = async (name: string, action: () => Promise<unknown>) => {
    setWorking(name);
    try { await action(); }
    finally { setWorking(null); }
  };

  const refreshUpstream = async () => {
    try { setReleaseInfo(await api.upstreamReleaseInfo()); }
    catch (error) { setUpstreamError(toAppError(error).detail); }
    try { setUpstreamState(await api.upstreamInstalledState()); }
    catch { /* a missing record means "not installed yet" */ }
  };

  useEffect(() => {
    void api.upstreamInstalledState().then(setUpstreamState).catch(() => setUpstreamState(null));
    void api.upstreamAria2Available().then(setAria2Available).catch(() => setAria2Available(false));
    const unlisten = listenAppEvent<UpstreamProgress>("upstream://progress", (event) => {
      setProgress(event.payload);
      if (event.payload.stage === "done") {
        setProgress(null);
        void refreshUpstream();
        toast.show(t("upstream.ready"), "green");
      }
    });
    return () => { void unlisten.then((dispose) => dispose()); };
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, []);

  const completeCheck = useCallback((key: string) => {
    pendingChecks.current.delete(key);
    if (pendingChecks.current.size === 0) setCheckingAll(false);
  }, []);

  // Stable per-key handlers: inline arrows would change identity every render and
  // restart the child cards' effects.
  const panelCheckDone = useCallback(() => completeCheck("panel"), [completeCheck]);
  const inventoryCheckDone = useCallback(() => completeCheck("inventory"), [completeCheck]);
  const laCheckDone = useCallback(() => completeCheck("la"), [completeCheck]);

  const checkUpstream = async (onDone?: () => void) => {
    setUpstreamWorking("check");
    setUpstreamError(null);
    try {
      setReleaseInfo(await api.upstreamReleaseInfo(true));
      setUpstreamState(await api.upstreamInstalledState());
    }
    catch (error) { setUpstreamError(toAppError(error).detail); }
    finally { setUpstreamWorking(null); onDone?.(); }
  };

  const checkAll = useCallback(() => {
    if (checkingAll) return;
    const pending = new Set(["panel", "upstream"]);
    if (csgoPath) { pending.add("la"); pending.add("inventory"); }
    pendingChecks.current = pending;
    setCheckingAll(true);
    setCheckAllToken((value) => value + 1);
    void checkUpstream(() => completeCheck("upstream"));
  }, [checkingAll, completeCheck, csgoPath]);

  const initialCheck = useRef(false);
  useEffect(() => {
    if (initialCheck.current) return;
    initialCheck.current = true;
    checkAll();
  }, [checkAll]);

  const cancelUpstream = async () => {
    try { await api.upstreamCancel(); }
    catch (error) { setUpstreamError(toAppError(error).detail); }
  };

  const launchUpstream = async () => {
    const exe = upstreamState?.upstream_panel_exe;
    if (!exe) return;
    await run("launch", async () => {
      try { await api.launchUpstreamPanel(exe); }
      catch (error) { reportError(error); }
    });
  };

  // Reinstalls the upstream component from its already-downloaded payload. This is
  // the only repair path: `repair_component` never downloads, it re-copies from the
  // local source and skips files whose bytes already match.
  const repairUpstream = async () => {
    if (!csgoPath || !!working) return;
    await run("repair", async () => {
      try {
        await api.repairComponent(csgoPath, "upstream");
        await refreshUpstream();
        await refreshAll();
        toast.show(t("install.repaired"), "green");
      } catch (error) {
        reportError(error);
      }
    });
  };

  const installUpstream = async () => {
    if (!csgoPath || !!upstreamWorking || !!working) return;
    await run("install", async () => {
      try {
        await api.installComponent(csgoPath, "upstream");
        await refreshUpstream();
      } catch (error) {
        // Cancelling is a user action, not a failure: the shared cancel flag makes
        // the install reject with "Upstream download was cancelled". Swallow it and
        // drop the frozen progress bar instead of raising the error modal.
        if (isCancellation(error)) {
          setProgress(null);
          return;
        }
        reportError(error);
      }
    });
  };

  const installAll = async () => {
    if (!csgoPath || !!working) return;
    await run("installAll", async () => {
      try {
        await api.installAllComponents(csgoPath);
        await refreshUpstream();
        await refreshAll();
      } catch (error) {
        reportError(error);
      }
    });
  };

  const uninstallComponent = async (componentId: string) => {
    if (!csgoPath || !!working) return;
    setConfirmAction(null);
    await run("uninstall", async () => {
      try {
        await api.uninstallComponent(csgoPath, componentId);
        await refreshUpstream();
        await refreshAll();
      } catch (error) {
        reportError(error);
      }
    });
  };

  const restoreAll = async () => {
    if (!csgoPath || !!working) return;
    setConfirmAction(null);
    await run("restoreAll", async () => {
      try {
        await api.restoreAllComponents(csgoPath);
        await refreshUpstream();
        await refreshAll();
      } catch (error) {
        reportError(error);
      }
    });
  };

  // The confirm modal drives every destructive action through one dispatch, so the
  // buttons only have to name the action they want confirmed.
  const runConfirmedAction = () => {
    const action = confirmAction;
    if (!action) return;
    if (action === "restore") { void restore(); return; }
    if (action === "pristine") { void pristine(); return; }
    if (action === "restoreAll") { void restoreAll(); return; }
    void uninstallComponent(action.slice("uninstall:".length));
  };

  const confirmCopy = (action: NonNullable<typeof confirmAction>): { title: string; body: string; accept: string } => {
    if (action === "pristine") {
      return { title: t("install.pristine"), body: t("install.confirmPristine"), accept: t("install.pristine") };
    }
    if (action === "restore") {
      return { title: t("install.restore"), body: t("install.confirmRestore"), accept: t("install.restore") };
    }
    if (action === "restoreAll") {
      return { title: t("install.restoreAll"), body: t("install.confirmRestoreAll"), accept: t("install.restoreAll") };
    }
    const id = action.slice("uninstall:".length);
    const label = id === "upstream" ? t("install.uninstallUpstream")
      : id === "la_plugins" ? t("install.uninstallLa")
        : t("install.uninstallInventory");
    return { title: label, body: t("install.confirmUninstall"), accept: label };
  };

  const restore = async () => {
    setConfirmAction(null);
    await run("restore", async () => {
      const result = await restorePayload();
      if (result) {
        setRestored(true);
        toast.show(t("install.restored"), "green");
      }
    });
  };

  const pristine = async () => {
    setConfirmAction(null);
    await run("pristine", async () => {
      const result = await restorePristineCs2();
      if (result) {
        setRestored(true);
        toast.show(t("install.pristineDone"), "green");
      }
    });
  };

  const diagnostics = async () => {
    await run("diagnostics", async () => {
      const result = await exportDiagnostics();
      if (!result) {
        toast.show(t("err.exportFailed"), "red");
        return;
      }
      setDiagnosticPath(result.path);
    });
  };

  const copyDiagnosticPath = async () => {
    if (!diagnosticPath) return;
    try {
      await writeClipboard(diagnosticPath);
      toast.show(t("common.copied"), "green");
    } catch {
      toast.show(t("common.copyFailed"), "red");
    }
  };

  const runChecks = async () => {
    if (!csgoPath) return;
    await run("checks", async () => {
      try { setChecks(await api.runInstallChecks(csgoPath)); }
      catch (error) { reportError(error); }
    });
  };

  const open = async (path: string) => {
    try { await openExternalPath(path); } catch (error) { reportError(error); }
  };

  return (
    <div className="installation-page">
      <section className={`inst-hero inst-hero--${tone}`}>
        <span className="inst-hero__icon" aria-hidden="true"><FileCheck2 size={22} /></span>
        <div className="inst-hero__main">
          <small>{t("install.status")}</small>
          <strong>{installation?.installed ? t(SOURCE_KEYS[source]) : t("install.notInstalled")}</strong>
          <span className="inst-hero__path">{directory?.selected ?? t("set.noCsgo")}</span>
          {installation && <p>{t(SOURCE_DESC_KEYS[source])}</p>}
          {!directory?.steam_found && (
            <p className="inst-hero__note">{t("set.steamNotDetected")}</p>
          )}
        </div>
        <div className="inst-hero__side">
          {installation?.installed && (
            <span className={`inst-hero__fact ${damaged ? "is-warning" : "is-healthy"}`}>
              <small>{t("st.files")}</small>
              <strong>{damaged ? t("install.damaged", { n: damaged }) : t("install.healthy", { n: installation.total })}</strong>
            </span>
          )}
          <div className="inst-hero__actions-row">
            <button className="inst-hero__btn" onClick={browse} title={t("set.browse") as string}>
              <FolderOpen size={13} />{t("set.browse")}
            </button>
            {alternatives.map((path) => (
              <button className="inst-hero__btn inst-hero__btn--alt" key={path} onClick={() => chooseDirectory(path)} title={path}>
                <code>{path}</code>
              </button>
            ))}
            {backupInfo && (
              <button className="inst-hero__btn inst-hero__backup" onClick={() => open(backupInfo.full)} title={backupInfo.full}>
                <FolderOpen size={14} />
                <span><small>{t("install.backup")}</small>{backupInfo.display}</span>
              </button>
            )}
          </div>
          {upstreamState?.upstream_panel_exe && (
            <button className="inst-hero__btn inst-hero__btn--launch" disabled={!!working} onClick={launchUpstream} title={upstreamState.upstream_panel_exe}>
              <PlayCircle size={13} />{working === "launch" ? t("install.working") : t("upstream.launchPanel")}
            </button>
          )}
          {!upstreamState && (
            <p className="inst-hero__note">{t("upstream.notInstalled")}</p>
          )}
        </div>
      </section>

      <OnlineUpdateSection
        toolbarExtra={
          <label className="upd-downloader">
            <span>{t("upstream.downloader")}</span>
            <Segmented<string>
              value={config?.downloader === "aria2" ? "aria2" : "builtin"}
              onChange={(value) => void updateConfig({ downloader: value })}
              options={[
                { value: "builtin", label: t("upstream.downloaderBuiltin") },
                ...(aria2Available ? [{ value: "aria2", label: t("upstream.downloaderAria2") }] : []),
              ]}
            />
          </label>
        }
        checkAllToken={checkAllToken}
        checkingAll={checkingAll}
        onCheckAll={checkAll}
        onPanelCheckDone={panelCheckDone}
        extraUpdatesAvailable={upstreamOutdated || inventoryUpdateAvailable}
      >
        <UpdateCard
          tone="upstream"
          icon={<PackageCheck size={20} />}
          title={t("upstream.title")}
          description={t("upstream.titleDesc")}
          status={upstreamStatus}
          actions={{
            onCheck: () => void checkUpstream(),
            onInstall: installUpstream,
            installed: !!upstreamState,
            checkBusy: upstreamWorking === "check",
            installBusy: working === "install",
            checkDisabled: !!upstreamWorking || !!working,
            installDisabled: !csgoPath || !!upstreamWorking || !!working || upstreamUpToDate,
            cancel: working === "install" ? { onClick: () => void cancelUpstream() } : undefined,
          }}
          current={{
            label: t("update.currentVersion"),
            value: upstreamState ? upstreamState.upstream_tag : t("update.notInstalled"),
          }}
          latest={{
            label: t("update.latestVersion"),
            value: releaseInfo ? releaseInfo.release.tag : t("update.notChecked"),
            highlight: upstreamOutdated,
          }}
          size={{
            label: t("update.size"),
            value: releaseInfo ? formatBytes(releaseInfo.release.size) : "--",
          }}
          progress={
            progress && progress.stage !== "done"
              ? {
                  percent: progressPct,
                  label: progress?.stage === "verifying"
                    ? t("upstream.verifying")
                    : t("upstream.progress", {
                        done: formatBytes(progress?.downloaded_bytes ?? 0),
                        total: formatBytes(progress?.total_bytes ?? 0),
                        speed: ((progress?.speed_bps ?? 0) / 1048576).toFixed(1),
                      }),
                }
              : null
          }
          footnote={upstreamError ? <div className="update-error">{upstreamError}</div> : null}
        />

        <InventoryPluginCard
          csgoPath={csgoPath}
          onError={reportError}
          checkToken={csgoPath ? checkAllToken : 0}
          onCheckDone={inventoryCheckDone}
          onUpdateAvailableChange={setInventoryUpdateAvailable}
        />
        <LaPluginBundleCard
          csgoPath={csgoPath}
          onError={reportError}
          checkToken={csgoPath ? checkAllToken : 0}
          onCheckDone={laCheckDone}
        />
      </OnlineUpdateSection>

      <div className="inst-groups">
        <section className="inst-group">
          <header className="inst-group__head">
            <ClipboardCheck size={17} aria-hidden="true" />
            <span><strong>{t("install.groupChecks")}</strong><small>{t("install.groupChecksDesc")}</small></span>
          </header>
          <div className="installation-actions">
            <button className="is-primary" disabled={!csgoPath || !!working} onClick={runChecks}>
              <ClipboardCheck size={17} />{working === "checks" ? t("install.working") : t("install.runChecks")}
            </button>
            <button disabled={!csgoPath || !!working} onClick={() => run("verify", verifyInstallation)}>
              <RefreshCw size={17} />{working === "verify" ? t("install.working") : t("install.verify")}
            </button>
            <button disabled={!csgoPath || !!working} onClick={() => void repairUpstream()}>
              <Wrench size={17} />{working === "repair" ? t("install.working") : t("install.repair")}
            </button>
          </div>
        </section>

        <section className="inst-group">
          <header className="inst-group__head">
            <Download size={17} aria-hidden="true" />
            <span><strong>{t("install.groupRepair")}</strong><small>{t("install.groupRepairDesc")}</small></span>
          </header>
          <div className="installation-actions">
            <button className="is-primary" disabled={!csgoPath || !!working} onClick={installAll}>
              <Download size={17} />{working === "installAll" ? t("install.working") : t("install.installAll")}
            </button>
            <button disabled={!csgoPath || !!working} onClick={() => setConfirmAction("uninstall:upstream")}>
              <Trash2 size={17} />{t("install.uninstallUpstream")}
            </button>
            <button disabled={!csgoPath || !!working} onClick={() => setConfirmAction("uninstall:la_plugins")}>
              <Trash2 size={17} />{t("install.uninstallLa")}
            </button>
            <button disabled={!csgoPath || !!working} onClick={() => setConfirmAction("uninstall:inventory_simulator")}>
              <Trash2 size={17} />{t("install.uninstallInventory")}
            </button>
          </div>
        </section>

        <section className="inst-group inst-group--danger">
          <header className="inst-group__head">
            <ArchiveRestore size={17} aria-hidden="true" />
            <span><strong>{t("install.groupRestore")}</strong><small>{t("install.groupRestoreDesc")}</small></span>
          </header>
          <div className="installation-actions">
            <button disabled={!installation?.restore_available || blocked || !!working} onClick={() => setConfirmAction("restore")}>
              <ArchiveRestore size={17} />{working === "restore" ? t("install.working") :
                t(installation?.restore_baseline === "pre_migration" ? "install.restorePrevious" : "install.restore")}
            </button>
            <button className="is-primary" disabled={!csgoPath || !!working} onClick={() => setConfirmAction("restoreAll")}>
              <Download size={17} />{working === "restoreAll" ? t("install.working") : t("install.restoreAll")}
            </button>
            <button className="is-danger"
              disabled={!csgoPath || installation?.source === "clean" || blocked || !!working} onClick={() => setConfirmAction("pristine")}>
              <Trash2 size={17} />{working === "pristine" ? t("install.working") : t("install.pristine")}
            </button>
            <button disabled={!!working} onClick={diagnostics}>
              <Stethoscope size={17} />{working === "diagnostics" ? t("install.working") : t("install.diagnostics")}
            </button>
          </div>
          <p className="inst-diagnostics-scope">{t("install.diagnosticsContents")}</p>
        </section>
      </div>

      {checks && (
        <section className={`install-check-report report-${checks.overall}`}>
          <div className="install-check-summary">
            <span><ClipboardCheck size={18} /><strong>{t("install.checkReport")}</strong></span>
            <span className="install-check-counts"><b className="check-pass">{checks.pass_count} {t("install.pass")}</b><b className="check-warn">{checks.warn_count} {t("install.warn")}</b><b className="check-fail">{checks.fail_count} {t("install.fail")}</b>{checks.blocking_fail_count > 0 && <b className="check-blocking">{checks.blocking_fail_count} {t("install.action.blocked")}</b>}</span>
          </div>
          <div className="install-check-list">
            {checks.checks.map((check) => {
              const Icon = check.status === "pass" ? CheckCircle2 : check.status === "warn" ? CircleAlert : CircleX;
              const copy = localizeInstallCheck(check, t);
              return <details className={`install-check check-${check.status} ${check.blocking ? "is-blocking" : ""}`} key={check.code} open={check.status === "fail" || (check.code === "MANAGED_FILES" && check.status !== "pass")}>
                <summary><Icon size={16} /><span><strong>{copy.title}</strong><small>{check.code}{check.blocking ? ` · ${t("install.action.blocked")}` : ""}</small></span></summary>
                <div><p><b>{t("install.evidence")}</b>{check.evidence}</p>{check.status !== "pass" && <><p><b>{t("install.cause")}</b>{copy.cause}</p><p><b>{t("install.solution")}</b>{copy.action}</p></>}</div>
              </details>;
            })}
          </div>
        </section>
      )}

      {diagnosticPath && (
        <div className="inst-exported">
          <span className="inst-exported__head">
            <CheckCircle2 size={16} aria-hidden="true" />
            <strong>{t("err.exportReady")}</strong>
          </span>
          <code className="inst-exported__path" title={diagnosticPath}>{diagnosticPath}</code>
          <span className="inst-exported__actions">
            <button onClick={() => open(diagnosticPath.replace(/[\\/][^\\/]+$/, ""))}>
              <FolderOpen size={14} /> {t("install.openDiagnosticFolder")}
            </button>
            <button onClick={copyDiagnosticPath}>
              <Copy size={14} /> {t("err.copyPath")}
            </button>
            <button onClick={() => setDiagnosticPath(null)}>{t("common.ok")}</button>
          </span>
        </div>
      )}

      {restored && (
        <button className="steam-verify" onClick={() => openExternalUrl("steam://validate/730")}>
          {t("install.openSteamVerify")}
        </button>
      )}
      <Modal
        open={!!confirmAction}
        title={confirmAction ? confirmCopy(confirmAction).title : ""}
        onClose={() => setConfirmAction(null)}
        footer={<>
          <button className="install-confirm-cancel" onClick={() => setConfirmAction(null)}>{t("common.cancel")}</button>
          <button className="install-confirm-accept" onClick={runConfirmedAction}>
            {confirmAction ? confirmCopy(confirmAction).accept : ""}
          </button>
        </>}
      >
        <p className="install-confirm-copy">{confirmAction ? confirmCopy(confirmAction).body : ""}</p>
      </Modal>
    </div>
  );
}
