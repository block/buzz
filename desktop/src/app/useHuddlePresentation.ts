import { useQueryClient } from "@tanstack/react-query";
import * as React from "react";
import {
  loadHuddleBackingChannelIds,
  rememberHuddleBackingChannelId,
} from "@/app/huddleBackingChannelStorage";
import { useAppNavigation } from "@/app/navigation/useAppNavigation";
import { channelsQueryKey } from "@/features/channels/hooks";
import {
  channelMessagesKey,
  channelWindowKey,
} from "@/features/messages/lib/messageQueryKeys";

export function useHuddlePresentation() {
  const [revealedHuddleChannelIds, setRevealed] = React.useState<
    ReadonlySet<string>
  >(() => new Set());
  const [huddleBackingChannelIds, setBacking] = React.useState<
    ReadonlySet<string>
  >(loadHuddleBackingChannelIds);
  const queryClient = useQueryClient();
  const { goChannel } = useAppNavigation();
  const viewHuddleChannel = React.useCallback(
    (channelId: string) => {
      rememberHuddleBackingChannelId(channelId);
      setBacking((current) =>
        current.has(channelId) ? current : new Set([...current, channelId]),
      );
      setRevealed((current) =>
        current.has(channelId) ? current : new Set([...current, channelId]),
      );
      void queryClient.invalidateQueries({ queryKey: channelsQueryKey });
      void queryClient.invalidateQueries({
        queryKey: channelMessagesKey(channelId),
      });
      void queryClient.invalidateQueries({
        queryKey: channelWindowKey(channelId),
      });
      void goChannel(channelId);
    },
    [goChannel, queryClient],
  );
  return {
    handleSidebarChannelSelect: (channelId: string) =>
      void goChannel(channelId),
    huddleBackingChannelIds,
    revealedHuddleChannelIds,
    isHuddleDrawerOpen: false,
    isHuddleRoom: false,
    isHuddleRoomStarting: false,
    viewHuddleChannel,
  };
}
