SET LOCAL lock_timeout = '5s';

CREATE TABLE operator_command_requests (
    community_id uuid NOT NULL,
    id uuid NOT NULL,
    kind text NOT NULL CHECK (kind IN ('rename_channel')),
    channel_id uuid NOT NULL,
    expected_name character varying(255) NOT NULL,
    new_name character varying(255) NOT NULL,
    proposed_by text NOT NULL,
    proposed_at timestamp with time zone DEFAULT now() NOT NULL,
    approved_by text,
    approved_at timestamp with time zone,
    executed_event_id text,
    executed_at timestamp with time zone,
    PRIMARY KEY (community_id, id),
    CONSTRAINT operator_command_requests_approval_shape
        CHECK ((approved_by IS NULL AND approved_at IS NULL)
        OR (approved_by IS NOT NULL AND approved_by <> proposed_by AND approved_at IS NOT NULL)),
    CONSTRAINT operator_command_requests_execution_shape
        CHECK ((executed_event_id IS NULL AND executed_at IS NULL)
        OR (approved_by IS NOT NULL AND executed_event_id IS NOT NULL AND executed_at IS NOT NULL))
);
