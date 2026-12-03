import type { RespondToMode } from "@/shared/api/types";
import {
  CreateAgentRespondToField,
  effectiveRespondToMode,
} from "./RespondToField";

export function OwnerOnlyAccessField({
  accessLocked,
  allowlist,
  disabled,
  mode,
  onAllowlistChange,
  onModeChange,
}: {
  accessLocked: boolean;
  allowlist: string[];
  disabled: boolean;
  mode: RespondToMode;
  onAllowlistChange: (allowlist: string[]) => void;
  onModeChange: (mode: RespondToMode) => void;
}) {
  return (
    <CreateAgentRespondToField
      allowlist={allowlist}
      anyoneLocked={accessLocked}
      disabled={disabled}
      mode={effectiveRespondToMode(mode, accessLocked)}
      onAllowlistChange={onAllowlistChange}
      onModeChange={onModeChange}
      variant="persona"
    />
  );
}
