import { useEffect } from "react";
import { TitleBar } from "../widgets/TitleBar/TitleBar";
import { Sidebar } from "../widgets/Sidebar/Sidebar";
import { ActivationGate } from "../widgets/ActivationGate";
import { FirstRunGate } from "../widgets/FirstRunGate/FirstRunGate";
import { ToastHost } from "../widgets/ToastHost/ToastHost";
import { ConfirmHost } from "../widgets/ConfirmHost/ConfirmHost";
import { SyncWorkingBanner } from "../widgets/SyncWorkingBanner/SyncWorkingBanner";
import { ImportProgressModal } from "../widgets/ImportProgressModal/ImportProgressModal";
import { HelperWatcher } from "../widgets/HelperWatcher";
import { BrowsersPage } from "../pages/browsers";
import { ProxiesPage } from "../pages/proxies";
import { ProxyShardPage } from "../pages/proxyshard";
import { ExtensionsPage } from "../pages/extensions";
import { PluginsPage } from "../pages/plugins";
import { BookmarksPage } from "../pages/bookmarks";
import { FoldersPage } from "../pages/folders";
import { AutomationPage } from "../pages/automation";
import { TrashPage } from "../pages/trash";
import { SettingsPage } from "../pages/settings";
import { useNav } from "../shared/model/navigation";
import { useLauncherWarning } from "../shared/hooks/useLauncherWarning";
import { trackSection } from "../shared/lib/analytics";

export function App() {
  const section = useNav((s) => s.section);
  const setSection = useNav((s) => s.setSection);

  useEffect(() => { void trackSection(section); }, [section]);
  // No Fingerprint nav item any more; bounce anyone still parked on it.
  useEffect(() => {
    if (section === "fingerprints") setSection("browsers");
  }, [section, setSection]);
  useLauncherWarning();

  return (
    <>
      <TitleBar />
      <ActivationGate>
        <HelperWatcher />
        <FirstRunGate>
          <div
            className="grid overflow-hidden bg-bg-weak-50 [grid-template-columns:240px_1fr] [@media(min-width:1700px)]:[grid-template-columns:280px_1fr]"
            style={{ height: "100vh", paddingTop: "var(--titlebar-h)" }}
          >
            <Sidebar />
            <main className="overflow-y-auto px-7 py-6">
              {/* Kept mounted while another page is open: coming back is instant and an
                  unfinished "new profile" form is still there. */}
              <div className={section === "browsers" ? "" : "hidden"}><BrowsersPage /></div>
              <div className={section === "plugins" ? "" : "hidden"}><PluginsPage /></div>
              {section === "proxies" && <ProxiesPage />}
              {section === "proxyshard" && <ProxyShardPage />}
              {section === "extensions" && <ExtensionsPage />}
              {section === "bookmarks" && <BookmarksPage />}
              {section === "folders" && <FoldersPage />}
              {section === "automation" && <AutomationPage />}
              {section === "trash" && <TrashPage />}
              {section === "settings" && <SettingsPage />}
            </main>
            <ToastHost />
            <ConfirmHost />
            <SyncWorkingBanner />
            <ImportProgressModal />
          </div>
        </FirstRunGate>
      </ActivationGate>
    </>
  );
}
