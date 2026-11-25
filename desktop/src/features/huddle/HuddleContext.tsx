import * as React from "react";

type HuddleTranscriptContext = {
  viewHuddleChannel: (channelId: string) => void;
  transcriptChannels: ReadonlySet<string>;
};

const HuddleContext = React.createContext<HuddleTranscriptContext | null>(null);

export function HuddleProvider({
  children,
  viewHuddleChannel,
  transcriptChannels,
}: HuddleTranscriptContext & { children: React.ReactNode }) {
  const value = React.useMemo(
    () => ({ viewHuddleChannel, transcriptChannels }),
    [viewHuddleChannel, transcriptChannels],
  );
  return (
    <HuddleContext.Provider value={value}>{children}</HuddleContext.Provider>
  );
}

export function useHuddle(): HuddleTranscriptContext {
  const value = React.useContext(HuddleContext);
  if (!value) throw new Error("useHuddle must be used within a HuddleProvider");
  return value;
}
