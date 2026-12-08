-- The daily sweep looks for games that were never ended and have no stored state;
-- only those few rows are in this index.
CREATE INDEX idx_games_open ON games(started_at) WHERE ended_at IS NULL;
