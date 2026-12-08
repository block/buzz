SET LOCAL lock_timeout = '5s';

ALTER TABLE webhook_gateway_messages
    DROP CONSTRAINT webhook_gateway_messages_content_check;
