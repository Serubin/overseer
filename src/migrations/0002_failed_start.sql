-- Why a start failed, from the worker-start receipt; written once at insert.
ALTER TABLE attempt ADD COLUMN failed_stage TEXT;
ALTER TABLE attempt ADD COLUMN last_error TEXT;
