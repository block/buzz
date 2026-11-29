SET LOCAL lock_timeout = '5s';

ALTER TABLE webhook_gateway_integrations
    DROP CONSTRAINT webhook_gateway_integrations_group_key_action_check,
    ADD CONSTRAINT webhook_gateway_integrations_group_key_action_check
        CHECK (group_key_action IN ('reply_in_thread', 'update_message', 'update_message_and_reply_in_thread')) NOT VALID;
