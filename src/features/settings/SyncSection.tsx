// Settings → Sync: pair the phone with the laptop once, then they keep each other up to date
// whenever both are on the same Wi-Fi (src-tauri/src/sync).
import { useEffect, useState } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { Laptop, Link2, RefreshCw, Smartphone, Wifi, WifiOff } from "lucide-react";
import { Button, Card, ConfirmDelete, Input, Segmented } from "../../components/ui";
import { toast } from "../../stores/toast";
import { cx } from "../../lib/format";
import { fmtDateTime } from "../../lib/dates";

interface HubInfo {
  name: string;
  address: string | null;
  port: number | null;
  pin: string | null;
  pinExpiresMs: number | null;
  phones: { deviceId: string; name: string; pairedAt: string; lastSeen: string | null }[];
}
interface PhoneStatus {
  paired: boolean;
  hubName: string | null;
  host: string | null;
  state: "idle" | "syncing" | "offline" | "error";
  message: string | null;
  lastSync: string | null;
  pending: number;
}
interface SyncInfo {
  role: "hub" | "phone";
  hub: HubInfo | null;
  phone: PhoneStatus | null;
}

export const syncApi = {
  info: () => invoke<SyncInfo>("sync_info"),
  pairOpen: () => invoke<HubInfo>("sync_pair_open"),
  pairClose: () => invoke<void>("sync_pair_close"),
  forget: (deviceId: string) => invoke<void>("sync_forget", { deviceId }),
  connect: (pin: string, keep: "laptop" | "phone", host?: string) => invoke<void>("sync_connect", { pin, keep, host: host || null }),
  now: () => invoke<boolean>("sync_now"),
  disconnect: () => invoke<void>("sync_disconnect"),
};

/** Refreshes everything on screen when the other device's changes arrive. */
export function useSyncEvents() {
  const qc = useQueryClient();
  useEffect(() => {
    const a = listen<{ remount?: boolean } | null>("sync://data-changed", async (e) => {
      const { loadSettings, useUI } = await import("../../stores/ui");
      await loadSettings();
      void qc.invalidateQueries();
      // A record made here got a new id on the laptop: reopen the page so nothing edits the old one.
      if (e.payload?.remount) useUI.setState((st) => ({ syncGeneration: (st.syncGeneration ?? 0) + 1 }));
    });
    const b = listen("sync://status", () => void qc.invalidateQueries({ queryKey: ["sync"] }));
    return () => {
      void a.then((f) => f());
      void b.then((f) => f());
    };
  }, [qc]);
}

function useSyncInfo() {
  return useQuery({ queryKey: ["sync"], queryFn: syncApi.info, refetchInterval: 5000 });
}

function Countdown({ until }: { until: number }) {
  const [now, setNow] = useState(Date.now());
  useEffect(() => {
    const t = setInterval(() => setNow(Date.now()), 1000);
    return () => clearInterval(t);
  }, []);
  const s = Math.max(0, Math.round((until - now) / 1000));
  return (
    <span className="tabular-nums">
      {Math.floor(s / 60)}:{String(s % 60).padStart(2, "0")}
    </span>
  );
}

function HubSync({ hub }: { hub: HubInfo }) {
  const qc = useQueryClient();
  const refresh = () => qc.invalidateQueries({ queryKey: ["sync"] });
  const open = hub.pin && hub.pinExpiresMs && hub.pinExpiresMs > Date.now();
  return (
    <div className="space-y-4">
      {hub.phones.length > 0 && (
        <div className="space-y-2">
          {hub.phones.map((p) => (
            <div key={p.deviceId} className="flex items-center gap-3 rounded-2xl bg-surface-2/60 px-3 py-2.5">
              <Smartphone size={18} className="shrink-0 text-accent" />
              <div className="min-w-0 flex-1 text-sm">
                <div className="font-medium">{p.name}</div>
                <div className="text-xs text-muted">{p.lastSeen ? `Last synced ${fmtDateTime(p.lastSeen)}` : `Paired ${fmtDateTime(p.pairedAt)}`}</div>
              </div>
              <ConfirmDelete
                iconOnly
                label="Stop syncing with this phone"
                onConfirm={() =>
                  syncApi
                    .forget(p.deviceId)
                    .then(refresh)
                    .catch((e) => toast.error(String(e)))
                }
              />
            </div>
          ))}
        </div>
      )}
      {open ? (
        <div className="rounded-2xl border border-accent/40 bg-accent-soft/50 p-4 text-center">
          <p className="text-sm text-muted">On your phone, open StudyMed → Settings → Sync and enter</p>
          <p className="font-display my-2 text-4xl tracking-[0.3em] tabular-nums">{hub.pin}</p>
          <p className="text-xs text-muted">
            Expires in <Countdown until={hub.pinExpiresMs!} /> · {hub.address ? `Laptop address ${hub.address}` : "Make sure the laptop is on Wi-Fi"}
          </p>
          <Button size="sm" variant="ghost" className="mt-2" onClick={() => syncApi.pairClose().then(refresh)}>
            Cancel
          </Button>
        </div>
      ) : (
        <div className="flex flex-wrap items-center gap-3">
          <Button
            icon={Link2}
            variant={hub.phones.length ? "secondary" : "primary"}
            onClick={() =>
              syncApi
                .pairOpen()
                .then(refresh)
                .catch((e) => toast.error(String(e)))
            }
          >
            {hub.phones.length ? "Pair another phone" : "Pair a phone"}
          </Button>
          <span className="text-xs text-muted">
            The first time, Windows may ask whether StudyMed can use the network. Choose <strong>Allow</strong> (private networks are enough).
          </span>
        </div>
      )}
    </div>
  );
}

function PhoneSync({ phone }: { phone: PhoneStatus }) {
  const qc = useQueryClient();
  const refresh = () => qc.invalidateQueries({ queryKey: ["sync"] });
  const [pin, setPin] = useState("");
  const [keep, setKeep] = useState<"laptop" | "phone">("laptop");
  const [host, setHost] = useState("");
  const [busy, setBusy] = useState(false);
  const [advanced, setAdvanced] = useState(false);

  if (!phone.paired) {
    const connect = async () => {
      if (keep === "phone" && !window.confirm("The laptop's StudyMed data will be replaced by this phone's (a copy is kept in its backups folder). Continue?")) return;
      setBusy(true);
      try {
        await syncApi.connect(pin, keep, host.trim() || undefined);
        toast.success("Connected. Your laptop and phone now stay in step.");
        setPin("");
      } catch (e) {
        toast.error(String(e));
      } finally {
        setBusy(false);
        void refresh();
      }
    };
    return (
      <div className="space-y-4">
        <ol className="list-decimal space-y-1 pl-5 text-sm text-muted">
          <li>Connect the laptop and phone to the same Wi-Fi.</li>
          <li>On the laptop, open StudyMed → Settings → Sync → Pair a phone.</li>
          <li>Enter the 6-digit PIN it shows.</li>
        </ol>
        <Input
          value={pin}
          onChange={(e) => setPin(e.target.value.replace(/\D/g, "").slice(0, 6))}
          inputMode="numeric"
          placeholder="6-digit PIN"
          className="!h-14 text-center font-mono text-2xl tracking-[0.4em]"
        />
        <div>
          <p className="mb-1.5 text-xs font-medium text-muted">Which data should both keep?</p>
          <Segmented
            value={keep}
            onChange={setKeep}
            options={[
              { value: "laptop", label: "The laptop's", icon: Laptop },
              { value: "phone", label: "This phone's", icon: Smartphone },
            ]}
          />
          <p className="mt-1.5 text-xs text-muted">
            {keep === "laptop"
              ? "This phone takes the laptop's data. What's on this phone now is saved in its backups folder first."
              : "The laptop takes this phone's data. What's on the laptop now is saved in its backups folder first."}
          </p>
        </div>
        {advanced ? (
          <Input value={host} onChange={(e) => setHost(e.target.value)} placeholder="Laptop address, e.g. 192.168.1.20 (optional)" />
        ) : (
          <button type="button" className="block text-xs text-accent" onClick={() => setAdvanced(true)}>
            Can't find the laptop? Enter its address
          </button>
        )}
        <Button variant="primary" icon={Link2} disabled={pin.length !== 6 || busy} onClick={connect}>
          {busy ? "Connecting…" : "Connect"}
        </Button>
      </div>
    );
  }

  const Icon = phone.state === "offline" || phone.state === "error" ? WifiOff : Wifi;
  return (
    <div className="space-y-4">
      <div className="flex items-center gap-3 rounded-2xl bg-surface-2/60 px-3 py-2.5">
        <Laptop size={18} className="shrink-0 text-accent" />
        <div className="min-w-0 flex-1 text-sm">
          <div className="font-medium">{phone.hubName ?? "Laptop"}</div>
          <div className={cx("flex items-center gap-1 text-xs", phone.state === "error" ? "text-danger" : "text-muted")}>
            <Icon size={12} />
            {phone.state === "syncing"
              ? "Syncing…"
              : phone.message ?? (phone.lastSync ? `Up to date · last synced ${fmtDateTime(phone.lastSync)}` : "Waiting for the first sync")}
          </div>
          {phone.pending > 0 && <div className="text-xs text-muted">{phone.pending} change{phone.pending > 1 ? "s" : ""} waiting to send</div>}
        </div>
      </div>
      <div className="flex flex-wrap items-center gap-3">
        <Button
          icon={RefreshCw}
          disabled={phone.state === "syncing" || busy}
          onClick={async () => {
            setBusy(true);
            try {
              await syncApi.now();
            } catch (e) {
              toast.error(String(e));
            } finally {
              setBusy(false);
              void refresh();
            }
          }}
        >
          Sync now
        </Button>
        <ConfirmDelete
          label="Disconnect"
          onConfirm={() =>
            syncApi
              .disconnect()
              .then(refresh)
              .catch((e) => toast.error(String(e)))
          }
        />
      </div>
    </div>
  );
}

export function SyncSection() {
  const info = useSyncInfo();
  const d = info.data;
  return (
    <Card className="p-5">
      <div className="mb-4 flex items-center gap-2">
        <Wifi size={16} className="text-accent" />
        <h2 className="font-semibold">Sync laptop & phone</h2>
      </div>
      <p className="-mt-2 mb-4 text-sm text-muted">
        {d?.role === "phone"
          ? "Pair once with StudyMed on your laptop. After that, whatever you add on either one shows up on the other whenever both are on the same Wi-Fi. Changes made away from home wait and go across when you're back."
          : "Pair your phone once. After that, whatever you add on either one shows up on the other whenever both are on the same Wi-Fi and StudyMed is running here (it keeps running in the tray). Nothing goes through the internet."}
      </p>
      {d?.hub && <HubSync hub={d.hub} />}
      {d?.phone && <PhoneSync phone={d.phone} />}
    </Card>
  );
}
