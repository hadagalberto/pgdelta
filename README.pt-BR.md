# pgdelta

Um CLI + biblioteca Rust de binário único que compara dois esquemas
PostgreSQL e gera um script de migração seguro e ordenado por dependências.
As fontes podem ser arquivos `.sql`, diretórios de arquivos `.sql` ("esquema
declarativo") ou bancos ao vivo (uma URL `postgres://` ou uma string libpq
`host=... dbname=...` no formato palavra-chave/valor), introspectados via `pg_catalog`
(PostgreSQL 13–18). A opção `--shadow` aplica o SQL em um banco descartável e
introspecta o resultado — o modo mais preciso, pois o próprio PostgreSQL
valida e normaliza o DDL.

Licença MIT. [Read in English](README.md).

## Instalação

O pgdelta ainda não é publicado no crates.io. Compile a partir do código-fonte
com um toolchain Rust (1.88 ou mais recente):

```sh
# Direto do git
cargo install --locked --git https://github.com/hadagalberto/pgdelta pgdelta

# Ou a partir de um clone
git clone https://github.com/hadagalberto/pgdelta && cd pgdelta
cargo install --locked --path crates/pgdelta
```

Quando houver releases publicadas, binários prontos para Linux, Windows e
macOS (com `SHA256SUMS`) serão anexados a cada release do GitHub.

## Recursos

* **Fontes**: arquivos `.sql`, diretórios de arquivos `.sql`, a saída de
  `pg_dump --schema-only` (linhas de sessão `SET`/`set_config`/`setval` e
  `OWNER TO` são aceitas e ignoradas) e bancos ao vivo (URLs `postgres://`
  ou strings libpq palavra-chave/valor),
  introspectados via `pg_catalog` (PostgreSQL 13–18). `--shadow` deixa o
  próprio PostgreSQL validar e normalizar as fontes SQL.
* **Objetos**: schemas, extensões, tabelas (colunas, defaults, identity,
  colunas geradas, `STORAGE`, partições), restrições primary key / unique /
  check / foreign key / exclusion, índices em tabelas e em views
  materializadas, views e views materializadas, sequências, enums, domínios,
  tipos compostos, funções e procedures, triggers, políticas de segurança em
  nível de linha, comentários e grants.
* **Ordenação**: um único grafo de dependências ordena criações, alterações
  e remoções, incluindo cadeias de views, foreign keys mútuas e referências
  entre schemas.
* **Segurança**: cada comando é classificado como destrutivo ou de bloqueio
  (veja [Análise de perigos](#análise-de-perigos)); `--fail-on-hazard`
  transforma perigos no código de saída 2 para a CI.
* **Planos online**: `--online` divide a migração em fases confirmadas
  (`ADD ... NOT VALID`, depois cada `VALIDATE` em sua própria transação,
  depois `SET NOT NULL`), cria índices `CONCURRENTLY` fora de transação e
  define `lock_timeout` em cada bloco.
* **Renomeações**: dicas `--rename` explícitas para tabelas, colunas e
  outros objetos; nunca inferidas. Renomear uma tabela também renomeia os
  nomes derivados de suas restrições e índices (`users_pkey` →
  `people_pkey`).
* **Apply**: `pgdelta apply` executa o plano no banco `--from`, bloco a
  bloco, para no primeiro erro e mostra o tempo de cada comando.
* **Filtros de schema**: `--schema` / `--exclude-schema` em `diff`, `apply`
  e `inspect`.
* **Segurança de conexão**: o TLS segue o `sslmode` da libpq (`prefer` por
  padrão, `require`, `verify-ca`, `verify-full`, `sslrootcert`). O pgdelta
  oculta os campos de credenciais reconhecidos ao exibir uma string de
  conexão. `PGDELTA_FROM` / `PGDELTA_TO` mantêm as URLs fora dos argumentos
  do processo.

Os casos em `crates/pgdelta-core/tests/cases` são verificados contra uma
matriz PostgreSQL 13–18 ao vivo: cada migração gerada é aplicada e o
`pg_dump` do resultado precisa ser igual ao `pg_dump` do alvo.

Veja [SPEC.md](SPEC.md) para o projeto,
[docs/SPEC-CHECKLIST.md](docs/SPEC-CHECKLIST.md) para a verificação de cada
requisito, [docs/parser.md](docs/parser.md) para a decisão sobre o parser e
o que não é modelado, e [docs/safety.md](docs/safety.md) para as regras de
segurança e suas citações oficiais do PostgreSQL.

## Uso

Os exemplos com arquivos SQL usam `examples/basic/` e a fixture sintética
do `pg_dump`. Os comandos dos dois READMEs são testados. Para executar os
exemplos com PostgreSQL, é preciso ter acesso a um servidor.
`pgdelta` abaixo é o binário instalado; num clone, `cargo run -p pgdelta --`
funciona da mesma forma.

```sh
# Gerar um script de migração (escreve migration.sql)
pgdelta diff --from examples/basic/old.sql --to examples/basic/new.sql \
  --output migration.sql

# Plano em JSON (seções, comandos, perigos, resumo)
pgdelta diff --from examples/basic/old.sql --to examples/basic/new.sql --json

# Plano seguro para produção em fases confirmadas, com lock_timeout = 5s
pgdelta diff --from examples/basic/old.sql --to examples/basic/new.sql --online

# Timeouts explícitos (também sem --online)
pgdelta diff --from examples/basic/old.sql --to examples/basic/new.sql \
  --lock-timeout 2s --statement-timeout 15min

# Dicas de renomeação explícitas (nunca inferidas silenciosamente)
pgdelta diff --from examples/basic/old.sql --to examples/basic/new.sql \
  --rename table.users=people --rename column.people.email=contact

# Apenas alguns schemas (repetível; --exclude-schema tem prioridade)
pgdelta diff --from examples/basic/old.sql --to examples/basic/new.sql \
  --schema public --exclude-schema audit

# Falhar no CI quando o plano contém perigos (código de saída 2)
pgdelta diff --from examples/basic/old.sql --to examples/basic/new.sql \
  --fail-on-hazard

# Analisar uma migração escrita à mão com as mesmas regras
pgdelta lint migration.sql --json

# Despejar o modelo normalizado de uma fonte (aceita saída do pg_dump)
pgdelta inspect examples/basic/old.sql
pgdelta inspect crates/pgdelta-core/tests/fixtures/pg_dump_17_schema.sql

# Comparar um banco ao vivo com um esquema declarativo; a URL vem do
# ambiente para que a senha não apareça na lista de processos
PGDELTA_FROM=postgres://user:pass@host/db \
  pgdelta diff --to examples/basic/new.sql

# Strings de conexão libpq palavra-chave/valor também funcionam (espaços em
# volta do "=" são opcionais; use aspas em valores com espaços)
PGDELTA_FROM="host=db.example port=5432 user=app dbname=app password='s3 cret'" \
  pgdelta diff --to examples/basic/new.sql

# Conexão criptografada que verifica o servidor contra uma CA privada
pgdelta diff --to examples/basic/new.sql \
  --from 'postgres://user@host/db?sslmode=verify-full&sslrootcert=ca.pem'

# Migrar o próprio banco ao vivo, em fases online
PGDELTA_FROM=postgres://user:pass@host/db \
  pgdelta apply --to examples/basic/new.sql --online --allow-hazards

# Deixar o PostgreSQL validar e normalizar fontes SQL em um banco shadow
pgdelta diff --from examples/basic/old.sql --to examples/basic/new.sql \
  --shadow postgres://user:pass@host/postgres
```

### O script

Cada bloco `BEGIN; ... COMMIT;` é uma transação; execute os blocos em
ordem. Sem `--online` normalmente há um único bloco; um valor de enum
adicionado ganha sua própria primeira transação, porque não pode ser usado
antes que ela seja confirmada. Com `--online` (ou uma opção de timeout) cada
bloco começa com `SET LOCAL lock_timeout` /
`statement_timeout`, e `--online` acrescenta as fases. Comandos que não
podem rodar em transação (`CREATE INDEX CONCURRENTLY`) vêm depois, numa
seção não transacional identificada que começa com um `SET` de sessão. Para
`examples/basic`, o plano `--online` começa assim:

```sql
BEGIN;

SET LOCAL lock_timeout = '5s';

DROP TABLE "public"."users";
...
ALTER TABLE "public"."posts" ADD CONSTRAINT "posts_user_id_not_null_check" CHECK ("user_id" IS NOT NULL) NOT VALID;
...
COMMIT;

BEGIN;

SET LOCAL lock_timeout = '5s';

ALTER TABLE "public"."posts" VALIDATE CONSTRAINT "posts_user_id_not_null_check";

COMMIT;
```

O script é escrito primeiro; depois, o resumo humano e os marcadores de
perigo vão para **stderr**, e SQL e JSON vão para **stdout**, para permitir
pipes. `--color auto|always|never` controla ANSI (`auto` respeita
`NO_COLOR`).

### `apply`

`pgdelta apply` planeja exatamente como `diff`, com `--from` sendo o banco a
migrar (precisa ser uma URL `postgres://` ou uma string libpq
palavra-chave/valor), e então executa os blocos em
ordem. Antes, mostra as contagens de comandos e o relatório de perigos; um
plano com perigos é recusado (código 2), a menos que `--allow-hazards` seja
passado, então revise-o antes com `pgdelta diff`. Cada comando mostra seu tempo
(`  ok     12.3 ms  ALTER TABLE ...`). No primeiro erro, o bloco atual sofre
rollback e o pgdelta sai com código 1; os blocos confirmados antes continuam
aplicados, então rodar `apply` de novo planeja apenas o que falta.

Cada leitura com `--shadow` cria e remove seu próprio banco temporário.
A role da conexão precisa da permissão `CREATE DATABASE`. Use fontes SQL
confiáveis para as permissões dessa role.

### Códigos de saída

| Código | Significado |
| ------ | ----------- |
| 0 | Sucesso (inclui "sem alterações"). |
| 1 | Erro operacional (fonte inválida, SQL inválido, dica de renomeação inválida, comando do `apply` que falhou). |
| 2 | Perigos encontrados com `--fail-on-hazard`, ou `apply` recusou um plano com perigos. |

### Análise de perigos

Cada comando é classificado como **destrutivo** (`DROP TABLE/SCHEMA/COLUMN`,
`DROP CONSTRAINT`, `DROP FUNCTION`, estreitamento de tipo, mudança de tipo
cujo cast pode falhar, remoção de valores de enum, `ADD COLUMN ... NOT NULL`
sem default) ou de **bloqueio** (`ALTER COLUMN TYPE` com reescrita,
`ADD COLUMN` com default volátil, `SET NOT NULL` sem `CHECK` validado, `ADD
CHECK/FOREIGN KEY` sem `NOT VALID`, `VALIDATE` na mesma transação que criou
a restrição, `CREATE INDEX` comum, `CREATE INDEX CONCURRENTLY` dentro de
transação). `--online` elimina os perigos de bloqueio que podem ser
tornados seguros sem alterar o esquema final; etapas destrutivas continuam
sendo informadas porque descartam dados. Uma linha de perigo fica assim:

```text
  [!] statement 1 [destructive] drop-table: DROP TABLE removes every row in the table; ...
      DROP TABLE "public"."users";
```

Os códigos e suas fontes no PostgreSQL estão em
[docs/safety.md](docs/safety.md).

## Desenvolvimento

```sh
cargo build --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all -- --check
cargo test --workspace
```

Os testes de integração ao vivo precisam de `PGDELTA_TEST_DATABASE_URL`
apontando para PostgreSQL 13–18 e de um cliente `pg_dump` pelo menos tão
novo quanto o servidor (a CI usa o `pg_dump` 18): o oráculo de convergência
roda `pg_dump --schema-only`. `PGDELTA_TEST_PGDUMP` muda o comando, por
exemplo `/usr/lib/postgresql/18/bin/pg_dump --schema-only --no-owner {url}`. Sem a variável, eles imprimem o motivo da
ignoração e retornam; a CI roda a matriz `postgres:13` … `postgres:18`.

Os testes de escala verificam esquemas grandes na execução padrão. Para
medir os tempos, defina `PGDELTA_TEST_TIMINGS=1` e execute
`cargo test --release -p pgdelta-core --test scaling`.

Fim de linha LF (`.gitattributes`). O repositório não é publicado no
crates.io.
