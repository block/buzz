import { Headphones, MessageSquareText } from "lucide-react";
import * as React from "react";

import type { TimelineMessage } from "@/features/messages/types";
import { relayClient } from "@/shared/api/relayClient";
import { KIND_HUDDLE_ENDED } from "@/shared/constants/kinds";
import { cn } from "@/shared/lib/cn";
import {
  Attachment,
  AttachmentAction,
  AttachmentActions,
  AttachmentContent,
  AttachmentDescription,
  AttachmentMedia,
  AttachmentTitle,
} from "@/shared/ui/attachment";
import { useHuddle } from "../HuddleContext";
import { isHuddleStartStale } from "../lib/huddleCardState";

type HuddleAttachmentProps = {
  channelId: string | null;
  className?: string;
  message: TimelineMessage;
};

function parseEphemeralChannelId(content: string): string | null {
  try {
    const parsed = JSON.parse(content) as { ephemeral_channel_id?: unknown };
    return typeof parsed.ephemeral_channel_id === "string"
      ? parsed.ephemeral_channel_id
      : null;
  } catch {
    return null;
  }
}

export function HuddleAttachment({
  channelId,
  className,
  message,
}: HuddleAttachmentProps) {
  const ephemeralChannelId = React.useMemo(
    () => parseEphemeralChannelId(message.body),
    [message.body],
  );
  const { viewHuddleChannel } = useHuddle();
  const [endedChannelId, setEndedChannelId] = React.useState<string | null>(
    null,
  );
  React.useEffect(() => {
    if (!channelId || !ephemeralChannelId) return;
    let disposed = false;
    const subscription = relayClient
      .subscribeToHuddleEvents(channelId, (event) => {
        if (
          !disposed &&
          event.kind === KIND_HUDDLE_ENDED &&
          parseEphemeralChannelId(event.content) === ephemeralChannelId
        ) {
          setEndedChannelId(ephemeralChannelId);
        }
      })
      .catch((error) =>
        console.error("[HuddleAttachment] subscription failed:", error),
      );
    return () => {
      disposed = true;
      void subscription.then((dispose) => dispose?.());
    };
  }, [channelId, ephemeralChannelId]);
  const displayEnded =
    endedChannelId === ephemeralChannelId ||
    isHuddleStartStale(message.createdAt);

  if (!ephemeralChannelId) {
    return (
      <Attachment
        className={cn("w-96 max-w-full shadow-none", className)}
        data-testid="huddle-attachment"
        state="error"
      >
        <AttachmentMedia>
          <Headphones />
        </AttachmentMedia>
        <AttachmentContent>
          <AttachmentTitle>Huddle unavailable</AttachmentTitle>
          <AttachmentDescription>
            This huddle card is missing session details.
          </AttachmentDescription>
        </AttachmentContent>
      </Attachment>
    );
  }

  return (
    <Attachment
      className={cn("w-96 max-w-full shadow-none", className)}
      data-testid="huddle-attachment"
      data-huddle-state={displayEnded ? "ended" : "active"}
    >
      <AttachmentMedia
        className={cn(
          !displayEnded &&
            "bg-primary/10 text-primary ring-1 ring-primary/20 dark:bg-primary/15",
        )}
      >
        <Headphones />
      </AttachmentMedia>
      <AttachmentContent>
        <AttachmentTitle>
          Huddle
          <span aria-hidden="true"> · </span>
          {displayEnded ? "Ended" : "In progress"}
        </AttachmentTitle>
      </AttachmentContent>
      <AttachmentActions>
        <AttachmentAction
          aria-label="View huddle"
          onClick={() => viewHuddleChannel(ephemeralChannelId)}
          size="sm"
          type="button"
          variant="ghost"
        >
          <MessageSquareText className="h-4 w-4" />
          View
        </AttachmentAction>
      </AttachmentActions>
    </Attachment>
  );
}
