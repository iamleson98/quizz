-- answers.question_id is a foreign key with ON DELETE CASCADE, but no index starts with it,
-- so deleting a question scanned the whole answers table.
CREATE INDEX idx_answers_question ON answers(question_id);
