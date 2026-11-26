import type { ReactNode } from "react";
import * as BuzzTheme from "@/app/BuzzThemeSurfaces";
import { HuddleProvider } from "@/features/huddle";
import { RemindMeLaterProvider } from "@/features/reminders/ui/RemindMeLaterProvider";

export function AppHuddleShell({
  children,
  currentPubkey,
  onViewHuddleChannel,
  revealedHuddleChannelIds,
}: {
  children: ReactNode;
  currentPubkey?: string;
  onViewHuddleChannel: (channelId: string) => void;
  revealedHuddleChannelIds: ReadonlySet<string>;
}) {
  return (
    <HuddleProvider
      viewHuddleChannel={onViewHuddleChannel}
      transcriptChannels={revealedHuddleChannelIds}
    >
      <RemindMeLaterProvider pubkey={currentPubkey}>
        <div className="buzz-huddle-shell relative h-dvh overflow-hidden overscroll-none">
          <div className="buzz-huddle-app-surface z-10 flex min-h-0 flex-row overflow-hidden bg-background">
            <BuzzTheme.GradientLayer />
            {children}
          </div>
        </div>
      </RemindMeLaterProvider>
    </HuddleProvider>
  );
}
