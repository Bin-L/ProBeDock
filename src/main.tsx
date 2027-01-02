import { createRoot } from "react-dom/client";
import { DebugPane } from "./DebugPane";
import { DevicePane } from "./DevicePane";
import { MacroDialog, ReplayDialog, Toasts } from "./Dialogs";
import { LogWorkspace } from "./LogWorkspace";
import { ProjectPane } from "./ProjectPane";
import { SettingsPage } from "./SettingsPage";
import { NavRail, SidePanel, StatusBar, TopBar } from "./Shell";
import { useWorkbench, type Panel } from "./workbench";
import "./style.css";

const PANELS: Record<Panel, { title: string; Pane: typeof DevicePane }> = {
  device: { title: "设备", Pane: DevicePane },
  project: { title: "工程", Pane: ProjectPane },
  debug: { title: "调试", Pane: DebugPane },
};

function App() {
  const w = useWorkbench();
  const panel = w.panel ? PANELS[w.panel] : null;
  return (
    <div className="app">
      <TopBar w={w} />
      <div className="body">
        <NavRail w={w} />
        {w.settings ? (
          <SettingsPage w={w} section={w.settings} />
        ) : (
          <>
            {panel && (
              <SidePanel key={w.panel} title={panel.title} onClose={() => w.setPanel(null)} onLeaveField={() => void w.autoSave()}>
                <panel.Pane w={w} />
              </SidePanel>
            )}
            <LogWorkspace w={w} />
          </>
        )}
      </div>
      <StatusBar w={w} />
      <MacroDialog w={w} />
      <ReplayDialog w={w} />
      <Toasts w={w} />
    </div>
  );
}

createRoot(document.getElementById("root")!).render(<App />);
