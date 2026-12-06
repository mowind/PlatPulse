-- Order delivery by (agent_epoch, boot_id, report_sequence) within a Boot so
-- an NTP step backward in created_at cannot deliver sequence N+1 before N,
-- while keeping an epoch/time index to pick the oldest Boot across Boots.
DROP INDEX reports_delivery_idx;

CREATE INDEX reports_delivery_idx
    ON reports (in_flight, agent_epoch, created_at, report_sequence, report_id);

CREATE INDEX reports_boot_delivery_idx
    ON reports (in_flight, agent_epoch, boot_id, report_sequence, report_id);
