CREATE TABLE people (id integer PRIMARY KEY, email text UNIQUE);
CREATE INDEX people_email_idx ON people (lower(email));
CREATE TABLE orders (id integer PRIMARY KEY, user_id integer REFERENCES people (id));
