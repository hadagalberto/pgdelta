CREATE TABLE users (id integer PRIMARY KEY, email text UNIQUE);
CREATE INDEX users_email_idx ON users (lower(email));
CREATE TABLE orders (id integer PRIMARY KEY, user_id integer REFERENCES users (id));
