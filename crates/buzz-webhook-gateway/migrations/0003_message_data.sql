ALTER TABLE webhook_gateway_messages
    ADD COLUMN message_data TEXT CHECK (message_data IS NULL OR octet_length(message_data) <= 16384);
