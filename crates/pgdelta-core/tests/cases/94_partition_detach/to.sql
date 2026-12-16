CREATE TABLE parent (id integer) PARTITION BY RANGE (id);
CREATE TABLE child (id integer);
