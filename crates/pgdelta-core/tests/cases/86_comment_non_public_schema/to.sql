CREATE SCHEMA app;
CREATE TABLE app.t (id integer, email text);
COMMENT ON COLUMN app.t.email IS 'login';
