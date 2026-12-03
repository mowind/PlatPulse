-- Order the delivery queue by generation time and, within one second, by the
-- sequence the Boot assigned. created_at keeps only whole seconds, so ordering
-- the tie by the random report_id could deliver a later Report first; the
-- Server then refused the earlier one as stale_report behind the sequence it
-- had already accepted.
CREATE INDEX reports_delivery_idx
    ON reports (in_flight, created_at, report_sequence, report_id);

DROP INDEX reports_in_flight_idx;
