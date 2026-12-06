-- Restore per-series observed_at indexes and add full primary-key tie-breakers
-- to the expiry indexes after migration 0079 moved source_observed_at into the
-- raw primary keys.
--
-- PostgreSQL counterpart of migrations/0082_metric_series_observed_at_indexes.sql;
-- both backends share the logical schema version 82.

CREATE INDEX node_metric_samples_series_observed_at_idx
    ON node_metric_samples (node_id, metric, observed_at);

CREATE INDEX host_metric_samples_series_observed_at_idx
    ON host_metric_samples (agent_id, metric, dimension, observed_at);

DROP INDEX node_metric_samples_observed_at_idx;
CREATE INDEX node_metric_samples_observed_at_idx
    ON node_metric_samples (observed_at, node_id, metric, source_observed_at);

DROP INDEX host_metric_samples_observed_at_idx;
CREATE INDEX host_metric_samples_observed_at_idx
    ON host_metric_samples (observed_at, agent_id, metric, dimension, source_observed_at);
