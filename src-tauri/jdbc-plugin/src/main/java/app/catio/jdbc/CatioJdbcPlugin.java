package app.catio.jdbc;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ArrayNode;
import com.fasterxml.jackson.databind.node.ObjectNode;

import java.io.BufferedReader;
import java.io.BufferedWriter;
import java.io.InputStreamReader;
import java.io.OutputStreamWriter;
import java.io.PrintStream;
import java.net.URLEncoder;
import java.math.BigDecimal;
import java.math.BigInteger;
import java.util.LinkedHashMap;
import java.util.Map;
import java.util.TreeMap;
import java.net.URL;
import java.net.URLClassLoader;
import java.nio.charset.StandardCharsets;
import java.nio.file.Path;
import java.sql.Connection;
import java.sql.DatabaseMetaData;
import java.sql.Date;
import java.sql.Driver;
import java.sql.DriverManager;
import java.sql.DriverPropertyInfo;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.ResultSetMetaData;
import java.sql.SQLException;
import java.sql.SQLFeatureNotSupportedException;
import java.sql.Statement;
import java.sql.Time;
import java.sql.Timestamp;
import java.sql.Types;
import java.time.temporal.TemporalAccessor;
import java.util.ArrayList;
import java.util.Collections;
import java.util.HashSet;
import java.util.List;
import java.util.Locale;
import java.util.Properties;
import java.util.ServiceLoader;
import java.util.Set;
import java.util.logging.Logger;

public final class CatioJdbcPlugin {
    private static final ObjectMapper MAPPER = new ObjectMapper();
    private static final int MAX_ROWS = 10_000;
    private static final JdbcDriverQuirks DEFAULT_QUIRKS = new JdbcDriverQuirks(false, false, false, false, false, false);
    private static final JdbcDriverQuirks USE_CATALOG_QUIRKS = new JdbcDriverQuirks(false, false, false, true, false, false);
    private static final JdbcDriverQuirks KINGBASE_QUIRKS = new JdbcDriverQuirks(false, false, false, false, true, false);
    private static final JdbcDriverQuirks YASHAN_QUIRKS = new JdbcDriverQuirks(true, true, false, false, false, false);
    private static final JdbcDriverQuirks IRIS_QUIRKS = new JdbcDriverQuirks(true, false, true, false, false, false);
    private static final JdbcDriverQuirks ORACLE_QUIRKS = new JdbcDriverQuirks(false, true, false, false, false, false);
    private static final JdbcDriverQuirks IOTDB_QUIRKS = new JdbcDriverQuirks(true, false, false, false, false, false);
    private static final JdbcDriverQuirks SCHEMALESS_QUIRKS = new JdbcDriverQuirks(true, false, false, false, false, true);
    private static final JdbcDriverQuirks CASSANDRA_QUIRKS = new JdbcDriverQuirks(false, false, false, false, true, false);
    private static final List<JdbcDriverQuirkRule> DRIVER_QUIRK_RULES = List.of(
        new JdbcDriverQuirkRule("jdbc:mysql:", USE_CATALOG_QUIRKS),
        new JdbcDriverQuirkRule("jdbc:mariadb:", USE_CATALOG_QUIRKS),
        new JdbcDriverQuirkRule("jdbc:starrocks:", USE_CATALOG_QUIRKS),
        new JdbcDriverQuirkRule("jdbc:doris:", USE_CATALOG_QUIRKS),
        new JdbcDriverQuirkRule("jdbc:hive2:", USE_CATALOG_QUIRKS),
        new JdbcDriverQuirkRule("jdbc:taos-rs:", USE_CATALOG_QUIRKS),
        new JdbcDriverQuirkRule("jdbc:taos:", USE_CATALOG_QUIRKS),
        new JdbcDriverQuirkRule("jdbc:kingbase", KINGBASE_QUIRKS),
        new JdbcDriverQuirkRule("jdbc:cassandra:", CASSANDRA_QUIRKS),
        new JdbcDriverQuirkRule("jdbc:yasdb:", YASHAN_QUIRKS),
        new JdbcDriverQuirkRule("jdbc:iris:", IRIS_QUIRKS),
        new JdbcDriverQuirkRule("jdbc:oracle:", ORACLE_QUIRKS),
        new JdbcDriverQuirkRule("jdbc:dm:", ORACLE_QUIRKS),
        new JdbcDriverQuirkRule("jdbc:iotdb:", IOTDB_QUIRKS),
        new JdbcDriverQuirkRule("jdbc:firebirdsql:", SCHEMALESS_QUIRKS),
        new JdbcDriverQuirkRule("jdbc:ucanaccess:", SCHEMALESS_QUIRKS)
    );
    private static String registeredDriverKey = "";
    private static final Map<Long,SessionRuntime.ActiveStatement> activeStatements = SessionRuntime.activeStatements;

    record JdbcDriverQuirks(
        boolean skipExecutionContext,
        boolean useOracleMetadata,
        boolean caseInsensitiveSchemaMetadata,
        boolean useCatalogFallbackSql,
        boolean ignoreCatalogForSchemaMetadata,
        boolean schemaless
    ) {
        JdbcDriverQuirks(
            boolean skipExecutionContext,
            boolean useOracleMetadata,
            boolean caseInsensitiveSchemaMetadata,
            boolean useCatalogFallbackSql,
            boolean ignoreCatalogForSchemaMetadata
        ) {
            this(
                skipExecutionContext,
                useOracleMetadata,
                caseInsensitiveSchemaMetadata,
                useCatalogFallbackSql,
                ignoreCatalogForSchemaMetadata,
                false
            );
        }
    }

    private record JdbcDriverQuirkRule(String urlPrefix, JdbcDriverQuirks quirks) {
    }

    private CatioJdbcPlugin() {
    }

    public static void main(String[] args) throws Exception {
        // Reserve original stdout exclusively for JSON-RPC frames; redirect any third-party
        // driver stdout chatter (e.g. kylin-jdbc Log4j fallback banner) to stderr.
        PrintStream rpcOut = System.out;
        System.setOut(System.err);
        java.util.concurrent.ThreadFactory daemon = task -> { Thread thread=new Thread(task,"catio-jdbc-request");thread.setDaemon(true);return thread; };
        java.util.concurrent.ExecutorService workers=new java.util.concurrent.ThreadPoolExecutor(8,8,0L,java.util.concurrent.TimeUnit.MILLISECONDS,
            new java.util.concurrent.ArrayBlockingQueue<>(128),daemon,new java.util.concurrent.ThreadPoolExecutor.AbortPolicy());
        java.util.concurrent.ExecutorService controls=new java.util.concurrent.ThreadPoolExecutor(2,2,0L,java.util.concurrent.TimeUnit.MILLISECONDS,
            new java.util.concurrent.ArrayBlockingQueue<>(64),daemon,new java.util.concurrent.ThreadPoolExecutor.AbortPolicy());
        try (BufferedReader reader=new BufferedReader(new InputStreamReader(System.in,StandardCharsets.UTF_8));
             BufferedWriter writer=new BufferedWriter(new OutputStreamWriter(rpcOut,StandardCharsets.UTF_8))) {
            String line;
            while((line=reader.readLine())!=null) {
                if(line.isBlank())continue;
                final String request=line;
                JsonNode header=MAPPER.readTree(request);
                String method=header.path("method").asText();
                if("close".equals(method)){writeResponse(writer,handleLine(request));break;}
                java.util.concurrent.ExecutorService executor=Set.of("cancelRequest","closeSession").contains(method)?controls:workers;
                try { executor.execute(()->{
                    try {writeResponse(writer,handleLine(request));}
                    catch(Exception error){ // never echo the request: it contains credentials
                        ObjectNode response=MAPPER.createObjectNode();response.set("id",header.path("id"));
                        response.set("error",MAPPER.createObjectNode().put("message","JDBC request processing failed"));
                        try{writeResponse(writer,response);}catch(Exception ignored){}
                    }
                }); } catch(java.util.concurrent.RejectedExecutionException busy) {
                    ObjectNode response=MAPPER.createObjectNode();response.set("id",header.path("id"));
                    response.set("error",MAPPER.createObjectNode().put("message","JDBC request queue is full"));writeResponse(writer,response);
                }
            }
        } finally {workers.shutdownNow();controls.shutdownNow();closeSharedConnection();}
    }
    private static void writeResponse(BufferedWriter writer,ObjectNode response) throws Exception {
        synchronized(writer){writer.write(MAPPER.writeValueAsString(response));writer.newLine();writer.flush();}
    }
    private static ObjectNode handleLine(String line) throws Exception {
        JsonNode request=MAPPER.readTree(line),id=request.path("id");
        ObjectNode response=MAPPER.createObjectNode();response.set("id",id.isMissingNode()?MAPPER.getNodeFactory().numberNode(1):id);
        String method=request.path("method").asText(),sessionId=request.path("params").path("sessionId").asText("");
        SessionRuntime.Session session=null;boolean locked=false;
        try {
            if(method.isBlank())throw new IllegalArgumentException("JDBC method required");
            JsonNode params=request.path("params"),connection=params.path("connection");
            if("close".equals(method)){closeSharedConnection();response.set("result",MAPPER.createObjectNode().put("ok",true));response.put("_dbx_close",true);return response;}
            if("cancelRequest".equals(method)) {
                long target=params.path("targetRequestId").asLong(-1);if(target<1)throw new IllegalArgumentException("Invalid cancellation request ID");
                boolean active=SessionRuntime.cancel(target,sessionId);
                response.set("result",MAPPER.createObjectNode().put("requested",true).put("active",active));return response;
            }
            if("closeSession".equals(method)){SessionRuntime.close(sessionId);response.set("result",MAPPER.createObjectNode().put("ok",true));return response;}
            session=SessionRuntime.lookup(sessionId,"openSession".equals(method));
            session.operation.lockInterruptibly();locked=true;
            SessionRuntime.enter(id.asLong(1),sessionId,session);
            registerDrivers(connection);
            response.set("result",handle(method,params,connection));
        } catch(Throwable error) {
            if("openSession".equals(method))SessionRuntime.close(sessionId);
            ObjectNode message=MAPPER.createObjectNode();message.put("message",formatErrorMessage(error));
            String sqlState = extractSqlState(error);
            if(sqlState != null)message.put("sql_state",sqlState);
            response.set("error",message);
        } finally {SessionRuntime.leave();if(locked)session.operation.unlock();}
        return response;
    }

    static String formatErrorMessage(Throwable error) {
        if (error == null) {
            return "JDBC request failed";
        }
        String topMsg = error.getMessage();
        String base = (topMsg == null || topMsg.isBlank()) ? error.getClass().getSimpleName() : topMsg.trim();
        StringBuilder sb = new StringBuilder(base);
        Set<Throwable> visited = Collections.newSetFromMap(new java.util.IdentityHashMap<>());
        visited.add(error);
        Throwable current = nextCause(error);
        int depth = 0;
        while (current != null && depth < 8 && visited.add(current)) {
            String causeMsg = current.getMessage();
            String causeType = current.getClass().getSimpleName();
            if (causeMsg != null && !causeMsg.isBlank()) {
                String trimmed = causeMsg.trim();
                if (!sb.toString().contains(trimmed)) {
                    sb.append(" | Caused by: ").append(causeType).append(": ").append(trimmed);
                }
            } else if (!sb.toString().contains(causeType)) {
                sb.append(" | Caused by: ").append(causeType);
            }
            current = nextCause(current);
            depth++;
        }
        return sb.toString();
    }

    private static Throwable nextCause(Throwable error) {
        if (error.getCause() != null && error.getCause() != error) {
            return error.getCause();
        }
        if (error instanceof SQLException sqlEx && sqlEx.getNextException() != null && sqlEx.getNextException() != error) {
            return sqlEx.getNextException();
        }
        return null;
    }

    private static String extractSqlState(Throwable error) {
        Set<Throwable> visited = Collections.newSetFromMap(new java.util.IdentityHashMap<>());
        Throwable current = error;
        int depth = 0;
        while (current != null && depth < 8 && visited.add(current)) {
            if (current instanceof SQLException sqlEx && sqlEx.getSQLState() != null && !sqlEx.getSQLState().isBlank()) {
                return sqlEx.getSQLState();
            }
            current = nextCause(current);
            depth++;
        }
        return null;
    }

    static void populateConnectionMetadata(Connection conn, ObjectNode result) {
        DatabaseMetaData md = null;
        try {
            md = conn.getMetaData();
        } catch (Throwable ignored) {
        }
        String product = "";
        String version = "";
        if (md != null) {
            try {
                String p = md.getDatabaseProductName();
                if (p != null) {
                    product = p.trim();
                }
            } catch (Throwable ignored) {
            }
            try {
                String v = md.getDatabaseProductVersion();
                if (v != null) {
                    version = v.trim();
                }
            } catch (Throwable ignored) {
            }
        }
        String combined = (product + " " + version).trim();
        if (!combined.isEmpty()) {
            result.put("version", combined);
        }
        if (md != null) {
            try {
                result.put("transactions", md.supportsTransactions());
            } catch (Throwable ignored) {
            }
            try {
                result.put("er", md.supportsIntegrityEnhancementFacility());
            } catch (Throwable ignored) {
            }
        }
        try {
            result.put("writable", !conn.isReadOnly());
        } catch (Throwable ignored) {
        }
    }

    static ObjectNode buildExecutionContext(Connection conn, JdbcDriverQuirks quirks) {
        String schema = null;
        String catalog = null;
        try {
            schema = emptyToNull(conn.getSchema());
        } catch (Throwable ignored) {
        }
        try {
            catalog = emptyToNull(conn.getCatalog());
        } catch (Throwable ignored) {
        }
        if (schema == null && quirks.useOracleMetadata()) {
            try (Statement statement = conn.createStatement();
                 ResultSet rows = statement.executeQuery("SELECT SYS_CONTEXT('USERENV','CURRENT_SCHEMA') FROM DUAL")) {
                if (rows != null && rows.next()) {
                    schema = emptyToNull(rows.getString(1));
                }
            } catch (SQLException ignored) {
            }
        }
        String preferred;
        if (quirks.schemaless()) {
            preferred = null;
        } else if (quirks.useCatalogFallbackSql()) {
            preferred = catalog != null ? catalog : schema;
        } else {
            // Schema-based engines (Vertica, Oracle, PG-style, Db2, etc.) must NOT
            // misreport the database/catalog name as a schema when getSchema() is null.
            preferred = schema;
        }
        ObjectNode out = MAPPER.createObjectNode();
        putNullable(out, "schema", schema);
        putNullable(out, "catalog", catalog);
        putNullable(out, "default_namespace", preferred);
        return out;
    }

    private static JsonNode handle(String method, JsonNode params, JsonNode connection) throws Exception {
        return switch (method) {
            case "testConnection", "connect", "openSession" -> {
                Connection conn = openConnection(connection);
                ObjectNode result = MAPPER.createObjectNode();
                result.put("ok", true);
                result.put("query_sessions",true);
                // Report product/version first and isolate each capability probe so
                // unsupported metadata methods never wipe out the real version string.
                populateConnectionMetadata(conn, result);
                yield result;
            }
            case "getExecutionContext" -> {
                Connection conn = openConnection(connection);
                yield buildExecutionContext(conn, driverQuirks(connection));
            }
            case "sessionStatus" -> {
                Connection conn=openConnection(connection);
                boolean auto=conn.getAutoCommit();
                yield MAPPER.createObjectNode().put("autoCommit",auto).put("transactionState",!auto?"manual":SessionRuntime.current().session().unmanagedTransaction?"unknown":"idle");
            }
            case "executeQuery" -> executeQuery(
                connection,
                requireText(params, "sql"),
                optionalText(params, "database"),
                optionalText(params, "schema"),
                positiveInt(params, "maxRows", MAX_ROWS),
                nonNegativeInt(params, "fetchSize", 0),
                nonNegativeInt(params, "timeoutSecs", -1),
                nonNegativeInt(params, "offsetRows", 0)
            );
            case "beginTransaction" -> beginTransaction(connection);
            case "commitTransaction" -> finishTransaction(connection, true);
            case "rollbackTransaction" -> finishTransaction(connection, false);
            case "executeUpdate" -> executeUpdate(connection, requireText(params, "sql"));
            case "getIndexes" -> getIndexes(connection, optionalText(params, "database"), optionalText(params, "schema"), requireText(params, "table"));
            case "getForeignKeys" -> getForeignKeys(connection, optionalText(params, "database"), optionalText(params, "schema"), requireText(params, "table"));
            case "getTriggers" -> getTriggers(connection, optionalText(params, "database"), optionalText(params, "schema"), requireText(params, "table"));
            case "getConstraints" -> getConstraints(connection, optionalText(params, "database"), optionalText(params, "schema"), requireText(params, "table"));
            case "getTableDdl" -> getTableDdl(
                connection,
                optionalText(params, "database"),
                optionalText(params, "schema"),
                requireText(params, "table"),
                params.has("includeStorage")
                    ? params.path("includeStorage").asBoolean(true)
                    : params.path("include_storage").asBoolean(true)
            );
            case "listExtendedObjects" -> listExtendedObjects(
                connection,
                optionalText(params, "database"),
                optionalText(params, "schema")
            );
            case "listDatabases" -> listDatabases(connection);
            case "listSchemas" -> listSchemas(connection, optionalText(params, "database"));
            case "listTables" -> listTables(connection, optionalText(params, "database"), optionalText(params, "schema"));
            case "listObjects", "list_objects" -> listObjects(
                connection,
                optionalText(params, "database"),
                optionalText(params, "schema")
            );
            case "getObjectSource", "get_object_source" -> getObjectSource(
                connection,
                optionalText(params, "database"),
                optionalText(params, "schema"),
                requireText(params, "name"),
                requireText(params, "object_type")
            );
            case "getColumns" -> getColumns(
                connection,
                optionalText(params, "database"),
                optionalText(params, "schema"),
                requireText(params, "table")
            );
            default -> throw new IllegalArgumentException("Unsupported JDBC plugin method: " + method);
        };
    }

    private static synchronized void registerDrivers(JsonNode connection) throws Exception {
        String driverKey = driverKey(connection);
        if (driverKey.equals(registeredDriverKey)) {
            return;
        }
        List<URL> urls = new ArrayList<>();
        JsonNode paths = connection.path("jdbc_driver_paths");
        if (paths.isArray()) {
            for (JsonNode path : paths) {
                String value = path.asText("").trim();
                if (!value.isEmpty()) {
                    urls.add(expandHome(value).toUri().toURL());
                }
            }
        }

        ClassLoader loader = urls.isEmpty()
            ? Thread.currentThread().getContextClassLoader()
            : new URLClassLoader(urls.toArray(URL[]::new), CatioJdbcPlugin.class.getClassLoader());
        Thread.currentThread().setContextClassLoader(loader);

        String driverClass = optionalText(connection, "jdbc_driver_class");
        String url = jdbcUrl(connection);
        if (driverClass != null) {
            try {
                Driver driver = (Driver) Class.forName(driverClass, true, loader).getDeclaredConstructor().newInstance();
                DriverManager.registerDriver(new DriverShim(driver));
                registeredDriverKey = driverKey;
                return;
            } catch (ClassNotFoundException missingClass) {
                boolean matched = registerServiceLoaderDrivers(loader, url);
                if (!matched && "com.gbasedbt.jdbc.Driver".equals(driverClass)) {
                    for (String legacyClass : List.of("com.gbasedbt.jdbc.IfxDriver", "com.informix.jdbc.IfxDriver")) {
                        try {
                            Driver fallback = (Driver) Class.forName(legacyClass, true, loader).getDeclaredConstructor().newInstance();
                            DriverManager.registerDriver(new DriverShim(fallback));
                            matched = true;
                            break;
                        } catch (ClassNotFoundException ignored) {
                        }
                    }
                }
                if (!matched) {
                    throw missingClass;
                }
                registeredDriverKey = driverKey;
                return;
            }
        }

        boolean loaded = registerServiceLoaderDrivers(loader, null);
        if (!loaded && !urls.isEmpty()) {
            throw new IllegalArgumentException("No JDBC driver was discovered. Enter the driver class name for this JAR.");
        }
        registeredDriverKey = driverKey;
    }

    private static boolean registerServiceLoaderDrivers(ClassLoader loader, String requiredUrl) {
        boolean matched = false;
        var it = ServiceLoader.load(Driver.class, loader).iterator();
        while (true) {
            Driver driver;
            try {
                if (!it.hasNext()) {
                    break;
                }
                driver = it.next();
            } catch (Throwable ignored) {
                continue;
            }
            if (requiredUrl != null) {
                if (!safeAcceptsUrl(driver, requiredUrl)) {
                    continue;
                }
            }
            try {
                DriverManager.registerDriver(new DriverShim(driver));
                matched = true;
            } catch (SQLException ignored) {
            }
        }
        return matched;
    }

    private static boolean safeAcceptsUrl(Driver driver, String url) {
        try {
            return driver.acceptsURL(url);
        } catch (Throwable ignored) {
            return false;
        }
    }

    private static Connection openConnection(JsonNode connection) throws SQLException {
        String url = jdbcUrl(connection);
        if (url == null) {
            throw new IllegalArgumentException("JDBC URL is required.");
        }
        String key = connectionKey(connection);
        SessionRuntime.Session session=SessionRuntime.current().session();
        synchronized(session) {
            if(session.closed)throw new SQLException("JDBC SQL session is closed");
            if(session.connection!=null&&key.equals(session.connectionKey)&&!session.connection.isClosed())return session.connection;
        }
        SessionRuntime.closeConnection(session);

        Properties properties = buildConnectionProperties(url, connection);
        Connection opened=DriverManager.getConnection(url,properties);
        synchronized(session) {
            if(session.closed){opened.close();throw new SQLException("JDBC SQL session closed while connecting");}
            session.connection=opened;session.connectionKey=key;
        }
        return opened;
    }

    static Properties buildConnectionProperties(String url, JsonNode connection) {
        Properties properties = new Properties();
        String username = optionalText(connection, "username");
        String password = optionalText(connection, "password");
        if (username != null) {
            properties.setProperty("user", username);
        }
        if (password != null) {
            properties.setProperty("password", password);
        }
        applyConnectTimeout(url, connection, properties);
        if (isOracleUrl(url)) {
            applyOracleProperties(connection, properties);
        }
        if (urlMatchesPrefix(url, "jdbc:exa:")) {
            if (connection.has("ssl_reject_unauthorized")
                && !connection.path("ssl_reject_unauthorized").asBoolean(true)
                && !urlHasParam(url, "validateservercertificate")) {
                properties.putIfAbsent("validateservercertificate", "0");
            }
        }
        if (urlMatchesPrefix(url, "jdbc:informix-sqli:") && !urlHasParam(url, "DELIMIDENT")) {
            properties.putIfAbsent("DELIMIDENT", "y");
        }
        if (urlMatchesPrefix(url, "jdbc:gbasedbt-sqli:")) {
            String urlDelim = getUrlParam(url, "DELIMIDENT");
            if (urlDelim == null || "y".equalsIgnoreCase(urlDelim)) {
                properties.putIfAbsent("DELIMIDENT", "y");
            }
            String urlSqlMode = getUrlParam(url, "SQLMODE");
            if (urlSqlMode == null || "gbase".equalsIgnoreCase(urlSqlMode)) {
                properties.putIfAbsent("SQLMODE", "gbase");
            }
        }
        return properties;
    }

    private static void applyConnectTimeout(String url, JsonNode connection, Properties properties) {
        int connectTimeoutSecs = positiveInt(connection, "connect_timeout_secs", 30);
        DriverManager.setLoginTimeout(connectTimeoutSecs);
        // Trino & Exasol strictly whitelist connection Properties and reject loginTimeout/connectTimeout.
        if (urlMatchesPrefix(url, "jdbc:trino:") || urlMatchesPrefix(url, "jdbc:exa:")) {
            return;
        }
        String value = Integer.toString(connectTimeoutSecs);
        properties.putIfAbsent("loginTimeout", value);
        properties.putIfAbsent("connectTimeout", value);
    }

    private static void applyOracleProperties(JsonNode connection, Properties properties) {
        properties.putIfAbsent("remarksReporting", "false");
        properties.putIfAbsent("restrictGetTables", "true");
        properties.putIfAbsent("includeSynonyms", "false");
        properties.putIfAbsent("oracle.jdbc.defaultRowPrefetch", "100");
        if (connection.path("sysdba").asBoolean(false)) {
            properties.putIfAbsent("internal_logon", "sysdba");
        }
    }

    private static JsonNode executeQuery(
        JsonNode connection,
        String sql,
        String database,
        String schema,
        int maxRows,
        int fetchSize,
        int timeoutSecs,
        int offsetRows
    ) throws SQLException {
        long start = System.nanoTime();
        Connection conn = openConnection(connection);
        boolean transactionSql=mayChangeTransactionMode(sql);
        if(transactionSql)SessionRuntime.current().session().unmanagedTransaction=true;
        else applyExecutionContext(connection, conn, database, schema);
        try (Statement statement = conn.createStatement()) {
            SessionRuntime.track(statement);
            int window = (int) Math.min(Integer.MAX_VALUE - 1L, (long) maxRows + offsetRows);
            applyStatementOptions(statement, window, fetchSize, timeoutSecs);
            SessionRuntime.checkCancelled();
            boolean hasResultSet = statement.execute(trimStatementSql(sql));
            ObjectNode result = MAPPER.createObjectNode();
            ArrayNode columns = MAPPER.createArrayNode();
            ArrayNode columnTypes = MAPPER.createArrayNode();
            ArrayNode rows = MAPPER.createArrayNode();
            boolean truncated = false;

            if (hasResultSet) {
                try (ResultSet rs = statement.getResultSet()) {
                    ResultSetMetaData meta = rs.getMetaData();
                    int columnCount = meta.getColumnCount();
                    for (int i = 1; i <= columnCount; i++) {
                        String label = meta.getColumnLabel(i);
                        columns.add(label == null || label.isBlank() ? meta.getColumnName(i) : label);
                        columnTypes.add(meta.getColumnTypeName(i));
                    }
                    int skipped = 0;
                    while (rs.next()) {
                        if (skipped < offsetRows) { skipped++; continue; }
                        if (rows.size() >= maxRows) {
                            truncated = true;
                            break;
                        }
                        ArrayNode row = MAPPER.createArrayNode();
                        for (int i = 1; i <= columnCount; i++) {
                            row.add(MAPPER.valueToTree(readValue(rs, meta, i)));
                        }
                        rows.add(row);
                    }
                }
            }

            result.set("columns", columns);
            result.set("column_types", columnTypes);
            result.set("rows", rows);
            result.put("affected_rows", hasResultSet ? 0 : Math.max(statement.getUpdateCount(), 0));
            result.put("execution_time_ms", (System.nanoTime() - start) / 1_000_000);
            result.put("truncated", truncated);
            return result;
        }
    }

    private static boolean mayChangeTransactionMode(String sql) {
        String text=sql.stripLeading();
        while(text.startsWith("--")||text.startsWith("/*")) {
            if(text.startsWith("--")){int end=text.indexOf('\n');if(end<0)return false;text=text.substring(end+1).stripLeading();}
            else {int end=text.indexOf("*/",2);if(end<0)return true;text=text.substring(end+2).stripLeading();}
        }
        return text.matches("(?is)^(BEGIN|START\\s+TRANSACTION|COMMIT|ROLLBACK|SAVEPOINT|RELEASE|CALL|EXEC|EXECUTE|DECLARE|DO|SET\\s+(AUTO|IMPLICIT)_?COMMIT|SET\\s+IMPLICIT_TRANSACTIONS)\\b.*");
    }

    private static JsonNode beginTransaction(JsonNode connection) throws SQLException {
        Connection conn = openConnection(connection);
        if (!conn.getMetaData().supportsTransactions()) throw new SQLException("Transactions are not supported by this JDBC driver");
        if (!conn.getAutoCommit() || SessionRuntime.current().session().unmanagedTransaction) throw new SQLException("A JDBC transaction is active or its state is unknown");
        conn.setAutoCommit(false);
        SessionRuntime.current().session().unmanagedTransaction=false;
        return MAPPER.createObjectNode().put("ok", true);
    }

    private static JsonNode finishTransaction(JsonNode connection, boolean commit) throws SQLException {
        Connection conn = openConnection(connection);
        if (conn.getAutoCommit()) {
            if(!commit && SessionRuntime.current().session().unmanagedTransaction) {
                try(Statement statement=conn.createStatement()){statement.execute("ROLLBACK");}
                SessionRuntime.current().session().unmanagedTransaction=false;
                return MAPPER.createObjectNode().put("ok",true);
            }
            throw new SQLException("No JDBC transaction is active");
        }
        try {
            if (commit) conn.commit(); else conn.rollback();
        } catch (SQLException failure) {
            // Never switch auto-commit back on after a failed rollback: some drivers
            // would commit outstanding work. Close the unusable connection instead.
            try { conn.rollback(); } catch (SQLException rollbackFailure) {
                SessionRuntime.failCurrent(); throw failure;
            }
            conn.setAutoCommit(true);
            throw failure;
        }
        conn.setAutoCommit(true);
        SessionRuntime.current().session().unmanagedTransaction=false;
        return MAPPER.createObjectNode().put("ok", true);
    }

    private static JsonNode executeUpdate(JsonNode connection, String sql) throws SQLException {
        Connection conn = openConnection(connection);
        if (conn.getAutoCommit()) throw new SQLException("Batch update requires an active transaction");
        try (Statement statement = conn.createStatement()) {
            SessionRuntime.track(statement);SessionRuntime.checkCancelled();
            return MAPPER.createObjectNode().put("affected_rows", Math.max(0, statement.executeUpdate(trimStatementSql(sql))));
        }
    }

    private static JsonNode getIndexes(JsonNode connection, String database, String schema, String table) throws SQLException {
        Connection conn = openConnection(connection);
        DatabaseMetaData meta = conn.getMetaData();
        JdbcDriverQuirks quirks = driverQuirks(connection);
        String catalog = metadataCatalog(database, quirks);
        String namespace = resolveSchemaPattern(meta, database, schema, quirks);
        ArrayNode result = indexes(meta, catalog, namespace, table);
        return result.isEmpty() && catalog != null ? indexes(meta, null, namespace, table) : result;
    }

    private static ArrayNode indexes(DatabaseMetaData meta, String catalog, String schema, String table) throws SQLException {
        Map<String, ObjectNode> indexes = new LinkedHashMap<>();
        Map<String, TreeMap<Integer, String>> columns = new LinkedHashMap<>();
        Map<String, TreeMap<Integer, ObjectNode>> columnDefs = new LinkedHashMap<>();
        try (ResultSet rs = meta.getIndexInfo(catalog, schema, table, false, false)) {
            if (rs != null) {
                while (rs.next()) {
                    String rawName = rs.getString("INDEX_NAME");
                    String rawColumn = rs.getString("COLUMN_NAME");
                    String name = rawName == null ? null : rawName.trim();
                    String column = rawColumn == null ? null : rawColumn.trim();
                    if (name == null || name.isEmpty() || column == null || column.isEmpty()
                        || rs.getShort("TYPE") == DatabaseMetaData.tableIndexStatistic) {
                        continue;
                    }
                    ObjectNode item = indexes.computeIfAbsent(name, k -> MAPPER.createObjectNode().put("name", k));
                    item.put("unique", !rs.getBoolean("NON_UNIQUE"));
                    item.put("method", rs.getShort("TYPE") == DatabaseMetaData.tableIndexHashed ? "hash" : "btree");
                    String filterCond = null;
                    try {
                        filterCond = rs.getString("FILTER_CONDITION");
                    } catch (SQLException | RuntimeException ignored) {
                    }
                    if (filterCond != null && !filterCond.isBlank()) {
                        item.put("predicate", filterCond.trim());
                    }
                    int ordinal = rs.getInt("ORDINAL_POSITION");
                    columns.computeIfAbsent(name, k -> new TreeMap<>()).put(ordinal, column);
                    ObjectNode cdef = MAPPER.createObjectNode();
                    cdef.put("name", column);
                    String ascDesc = null;
                    try {
                        ascDesc = rs.getString("ASC_OR_DESC");
                    } catch (SQLException | RuntimeException ignored) {
                    }
                    if ("A".equalsIgnoreCase(ascDesc)) cdef.put("order", "ASC");
                    else if ("D".equalsIgnoreCase(ascDesc)) cdef.put("order", "DESC");
                    columnDefs.computeIfAbsent(name, k -> new TreeMap<>()).put(ordinal, cdef);
                }
            }
        } catch (SQLFeatureNotSupportedException | UnsupportedOperationException | AbstractMethodError | NullPointerException unsupported) {
            return MAPPER.createArrayNode();
        }
        ArrayNode result = MAPPER.createArrayNode();
        indexes.forEach((name, item) -> {
            item.put("columns", String.join(", ", columns.get(name).values()));
            ArrayNode defs = MAPPER.createArrayNode();
            TreeMap<Integer, ObjectNode> map = columnDefs.get(name);
            if (map != null) map.values().forEach(defs::add);
            item.set("column_defs", defs);
            result.add(item);
        });
        return result;
    }

    private static JsonNode getForeignKeys(JsonNode connection, String database, String schema, String table) throws SQLException {
        Connection conn = openConnection(connection);
        DatabaseMetaData meta = conn.getMetaData();
        JdbcDriverQuirks quirks = driverQuirks(connection);
        String catalog = metadataCatalog(database, quirks);
        String namespace = resolveSchemaPattern(meta, database, schema, quirks);
        ArrayNode result = foreignKeys(meta, catalog, namespace, table);
        return result.isEmpty() && catalog != null ? foreignKeys(meta, null, namespace, table) : result;
    }

    private static ArrayNode foreignKeys(DatabaseMetaData meta, String catalog, String schema, String table) throws SQLException {
        ArrayNode result = MAPPER.createArrayNode();
        try (ResultSet rs = meta.getImportedKeys(catalog, schema, table)) {
            if (rs != null) {
                while (rs.next()) {
                    String fkCol = rs.getString("FKCOLUMN_NAME");
                    String pkTable = rs.getString("PKTABLE_NAME");
                    String pkCol = rs.getString("PKCOLUMN_NAME");
                    if (fkCol == null || pkTable == null || pkCol == null) {
                        continue;
                    }
                    ObjectNode item = result.addObject();
                    String refSchema = rs.getString("PKTABLE_SCHEM");
                    if (refSchema == null || refSchema.isBlank()) refSchema = rs.getString("PKTABLE_CAT");
                    String fromSchema = rs.getString("FKTABLE_SCHEM");
                    if (fromSchema == null || fromSchema.isBlank()) fromSchema = rs.getString("FKTABLE_CAT");
                    item.put("ref_schema", refSchema);
                    item.put("from_schema", fromSchema);
                    item.put("key_seq", rs.getInt("KEY_SEQ"));
                    item.put("column", fkCol.trim());
                    item.put("references", (refSchema == null || refSchema.isBlank() ? "" : refSchema.trim() + ".")
                        + pkTable.trim() + "." + pkCol.trim());
                    item.put("ref_table", pkTable.trim());
                    item.put("ref_column", pkCol.trim());
                    item.put("constraint_name", rs.getString("FK_NAME"));
                    item.put("on_delete", foreignKeyRule(rs.getShort("DELETE_RULE")));
                    item.put("on_update", foreignKeyRule(rs.getShort("UPDATE_RULE")));
                }
            }
        } catch (SQLFeatureNotSupportedException | UnsupportedOperationException | AbstractMethodError | NullPointerException unsupported) {
            return MAPPER.createArrayNode();
        }
        return result;
    }

    private static String foreignKeyRule(short rule) {
        return switch (rule) {
            case DatabaseMetaData.importedKeyCascade -> "CASCADE";
            case DatabaseMetaData.importedKeyRestrict -> "RESTRICT";
            case DatabaseMetaData.importedKeySetNull -> "SET NULL";
            case DatabaseMetaData.importedKeySetDefault -> "SET DEFAULT";
            default -> "NO ACTION";
        };
    }

    private static void applyStatementOptions(Statement statement, int maxRows, int fetchSize, int timeoutSecs)
        throws SQLException {
        statement.setMaxRows((int) Math.min(Integer.MAX_VALUE, (long) maxRows + 1L));
        if (fetchSize > 0) {
            try {
                statement.setFetchSize(fetchSize);
            } catch (SQLFeatureNotSupportedException ignored) {
            }
        }
        if (timeoutSecs >= 0) {
            try {
                statement.setQueryTimeout(timeoutSecs);
            } catch (SQLFeatureNotSupportedException ignored) {
            }
        }
    }

    private static String trimStatementSql(String sql) {
        return sql == null ? "" : sql.trim().replaceFirst(";\\s*$", "");
    }

    static void applyExecutionContext(JsonNode connection, Connection conn, String database, String schema) {
        JdbcDriverQuirks quirks = driverQuirks(connection);
        if (quirks.skipExecutionContext()) {
            return;
        }
        String catalog = emptyToNull(database);
        if (catalog != null) {
            try {
                conn.setCatalog(catalog);
            } catch (SQLException | AbstractMethodError | RuntimeException ignored) {
            }
            if (quirks.useCatalogFallbackSql()) {
                applyUseCatalogFallback(conn, catalog);
            }
        }
        String targetSchema = emptyToNull(schema);
        if (targetSchema != null) {
            try {
                conn.setSchema(targetSchema);
            } catch (SQLException | AbstractMethodError | RuntimeException ignored) {
            }
        }
    }

    private static void applyUseCatalogFallback(Connection conn, String catalog) {
        try (Statement statement = conn.createStatement()) {
            statement.execute("USE " + quoteJdbcIdentifier(catalog));
        } catch (SQLException | AbstractMethodError ignored) {
        }
    }

    private static String quoteJdbcIdentifier(String identifier) {
        if (identifier != null && identifier.matches("[A-Za-z_][A-Za-z0-9_]*")) {
            return identifier;
        }
        return "`" + identifier.replace("`", "``") + "`";
    }

    static JdbcDriverQuirks driverQuirks(JsonNode connection) {
        String url = optionalText(connection, "connection_string");
        for (JdbcDriverQuirkRule rule : DRIVER_QUIRK_RULES) {
            if (urlMatchesPrefix(url, rule.urlPrefix())) {
                return rule.quirks();
            }
        }
        if (isKyuubiDriver(connection)) {
            return USE_CATALOG_QUIRKS;
        }
        return DEFAULT_QUIRKS;
    }

    private static boolean isKyuubiDriver(JsonNode connection) {
        String driverClass = optionalText(connection, "jdbc_driver_class");
        if (driverClass != null && driverClass.toLowerCase(Locale.ROOT).contains("kyuubi")) {
            return true;
        }
        JsonNode paths = connection.path("jdbc_driver_paths");
        if (!paths.isArray()) {
            return false;
        }
        for (JsonNode path : paths) {
            if (path.asText("").toLowerCase(Locale.ROOT).contains("kyuubi")) {
                return true;
            }
        }
        return false;
    }

    private static boolean urlMatchesPrefix(String url, String prefix) {
        return url != null && url.regionMatches(true, 0, prefix, 0, prefix.length());
    }

    private static JsonNode listDatabases(JsonNode connection) throws SQLException {
        ArrayNode result = MAPPER.createArrayNode();
        Connection conn = openConnection(connection);
        if (driverQuirks(connection).useOracleMetadata()) {
            return result;
        }
        try (ResultSet rs = conn.getMetaData().getCatalogs()) {
            if (rs != null) {
                while (rs.next()) {
                    String name = rs.getString("TABLE_CAT");
                    addDatabase(result, name);
                }
            }
        } catch (SQLFeatureNotSupportedException | AbstractMethodError | RuntimeException ignored) {
        }
        addDatabase(result, optionalText(connection, "database"));
        try {
            addDatabase(result, conn.getCatalog());
        } catch (SQLFeatureNotSupportedException | AbstractMethodError ignored) {
        }
        return result;
    }

    private static void addDatabase(ArrayNode result, String name) {
        if (name == null || name.isBlank()) {
            return;
        }
        for (JsonNode item : result) {
            if (name.equals(item.path("name").asText())) {
                return;
            }
        }
        ObjectNode item = MAPPER.createObjectNode();
        item.put("name", name);
        result.add(item);
    }

    private static JsonNode listSchemas(JsonNode connection, String database) throws SQLException {
        return listSchemas(openConnection(connection), database, driverQuirks(connection));
    }

    static JsonNode listSchemas(Connection conn, String database, JdbcDriverQuirks quirks) throws SQLException {
        ArrayNode result = MAPPER.createArrayNode();
        if (quirks.schemaless()) {
            return result;
        }
        String catalog = metadataCatalog(database, quirks);
        if (quirks.useOracleMetadata()) {
            return oracleListSchemas(conn);
        }
        DatabaseMetaData meta = conn.getMetaData();
        if (quirks.caseInsensitiveSchemaMetadata()) {
            try (ResultSet rs = meta.getSchemas(catalog, null)) {
                appendSchemas(result, rs, true);
            } catch (SQLException | IndexOutOfBoundsException | UnsupportedOperationException | AbstractMethodError ignored) {
                try (ResultSet rs = meta.getSchemas()) {
                    appendSchemas(result, rs, true);
                } catch (SQLException | IndexOutOfBoundsException | UnsupportedOperationException | AbstractMethodError ignoredLegacy) {
                    // Both overloads may be absent on legacy drivers; try the actual default schema below.
                }
            }
            try (ResultSet rs = meta.getSchemas(null, null)) {
                appendSchemas(result, rs, true);
            } catch (SQLException | IndexOutOfBoundsException | UnsupportedOperationException | AbstractMethodError ignored) {
            }
        } else {
            try (ResultSet rs = meta.getSchemas(catalog, null)) {
                appendSchemas(result, rs, false);
            } catch (IndexOutOfBoundsException | UnsupportedOperationException | AbstractMethodError ignored) {
                fallbackLegacyGetSchemas(meta, result, false);
            } catch (SQLException e) {
                if (!isUnsupportedSchemaMetadataError(e)) {
                    throw e;
                }
                fallbackLegacyGetSchemas(meta, result, false);
            }
            if (result.isEmpty() && catalog != null) {
                try (ResultSet rs = meta.getSchemas(null, null)) {
                    appendSchemas(result, rs, false);
                } catch (IndexOutOfBoundsException | UnsupportedOperationException | AbstractMethodError ignored) {
                } catch (SQLException e) {
                    if (!isUnsupportedSchemaMetadataError(e)) {
                        throw e;
                    }
                }
            }
        }
        if (result.isEmpty() && quirks.useCatalogFallbackSql()) {
            appendCatalogsAsSchemas(meta, result, quirks.caseInsensitiveSchemaMetadata());
        }
        if (result.isEmpty()) {
            try {
                String schema = conn.getSchema();
                if (schema != null && !schema.isBlank() && !looksLikeFilePath(schema)) {
                    addSchema(result, schema, quirks.caseInsensitiveSchemaMetadata());
                }
            } catch (SQLException | IndexOutOfBoundsException | UnsupportedOperationException | AbstractMethodError ignored) {
            }
        }
        if (result.isEmpty()) {
            appendCatalogsAsSchemas(meta, result, quirks.caseInsensitiveSchemaMetadata());
        }
        return result;
    }

    private static boolean isUnsupportedSchemaMetadataError(SQLException e) {
        if (e instanceof SQLFeatureNotSupportedException) {
            return true;
        }
        String state = e.getSQLState();
        if (state != null) {
            String upperState = state.trim().toUpperCase(Locale.ROOT);
            if (upperState.startsWith("0A") || "IX000".equals(upperState)) {
                return true;
            }
        }
        String msg = e.getMessage();
        if (msg == null) {
            return false;
        }
        String lower = msg.toLowerCase(Locale.ROOT);
        return lower.contains("not supported")
            || lower.contains("unsupported")
            || lower.contains("not implemented")
            || msg.contains("不支持")
            || msg.contains("未实现");
    }

    private static void fallbackLegacyGetSchemas(DatabaseMetaData meta, ArrayNode result, boolean caseInsensitive) throws SQLException {
        try (ResultSet rs = meta.getSchemas()) {
            appendSchemas(result, rs, caseInsensitive);
        } catch (IndexOutOfBoundsException | UnsupportedOperationException | AbstractMethodError ignoredLegacy) {
        } catch (SQLException e) {
            if (!isUnsupportedSchemaMetadataError(e)) {
                throw e;
            }
        }
    }

    private static void appendCatalogsAsSchemas(DatabaseMetaData meta, ArrayNode result, boolean caseInsensitive) {
        try (ResultSet rs = meta.getCatalogs()) {
            if (rs != null) {
                while (rs.next()) {
                    String cat = rs.getString("TABLE_CAT");
                    if (cat != null && !cat.isBlank() && !looksLikeFilePath(cat)) {
                        addSchema(result, cat, caseInsensitive);
                    }
                }
            }
        } catch (SQLException | IndexOutOfBoundsException | UnsupportedOperationException | AbstractMethodError ignored) {
        }
    }

    private static boolean looksLikeFilePath(String value) {
        if (value == null) {
            return false;
        }
        String lower = value.trim().toLowerCase(Locale.ROOT);
        return lower.contains("/")
            || lower.contains("\\")
            || lower.endsWith(".fdb")
            || lower.endsWith(".accdb")
            || lower.endsWith(".mdb");
    }

    private static JsonNode listTables(JsonNode connection, String database, String schema) throws SQLException {
        return listTables(openConnection(connection), connection, database, schema);
    }

    static JsonNode listTables(Connection conn, JsonNode connection, String database, String schema) throws SQLException {
        ArrayNode result = MAPPER.createArrayNode();
        JdbcDriverQuirks quirks = driverQuirks(connection);
        if (quirks.useOracleMetadata()) {
            return oracleListTables(conn, oracleEffectiveSchema(conn, schema));
        }
        String url = jdbcUrl(connection);
        if (isCassandraUrl(url)) {
            String ks = cassandraEffectiveKeyspace(conn, database, schema);
            if (ks != null) {
                ArrayNode live = cassandraListTables(conn, ks);
                if (live != null) {
                    return live;
                }
            }
        }
        String[] types = new String[] {"TABLE", "VIEW", "MATERIALIZED VIEW", "SYSTEM TABLE", "SYSTEM VIEW"};
        DatabaseMetaData meta = conn.getMetaData();
        String catalog = metadataCatalog(database, quirks);
        String schemaPattern = resolveSchemaPattern(meta, database, schema, quirks);
        appendTables(result, meta, catalog, schemaPattern, types);
        if (result.isEmpty() && catalog != null) {
            appendTables(result, meta, null, schemaPattern, types);
        }
        return result;
    }

    private static JsonNode listObjects(JsonNode connection, String database, String schema) throws SQLException {
        return listObjects(openConnection(connection), connection, database, schema);
    }

    static JsonNode listObjects(Connection conn, JsonNode connection, String database, String schema) throws SQLException {
        ArrayNode result = MAPPER.createArrayNode();
        if (driverQuirks(connection).useOracleMetadata()) {
            return oracleListObjects(conn, oracleEffectiveSchema(conn, schema), schema);
        }
        String url = jdbcUrl(connection);
        boolean usedCassandraTables = false;
        if (isCassandraUrl(url)) {
            String ks = cassandraEffectiveKeyspace(conn, database, schema);
            if (ks != null) {
                ArrayNode live = cassandraListTables(conn, ks);
                if (live != null) {
                    for (JsonNode tbl : live) {
                        ObjectNode item = MAPPER.createObjectNode();
                        item.put("name", tbl.path("name").asText());
                        item.put("object_type", tbl.path("table_type").asText("TABLE"));
                        putNullable(item, "schema", schema);
                        item.putNull("comment");
                        result.add(item);
                    }
                    usedCassandraTables = true;
                }
            }
        }
        DatabaseMetaData meta = conn.getMetaData();
        JdbcDriverQuirks quirks = driverQuirks(connection);
        String catalog = metadataCatalog(database, quirks);
        String schemaPattern = resolveSchemaPattern(meta, database, schema, quirks);

        if (!usedCassandraTables) {
            String[] tableTypes = new String[] {"TABLE", "VIEW", "MATERIALIZED VIEW", "SYSTEM TABLE", "SYSTEM VIEW"};
            appendTableObjects(result, meta, catalog, schemaPattern, schema, tableTypes);
            if (result.isEmpty() && catalog != null) {
                appendTableObjects(result, meta, null, schemaPattern, schema, tableTypes);
            }
        }

        try (ResultSet rs = meta.getProcedures(catalog, schemaPattern, "%")) {
            if (rs != null) {
                while (rs.next()) {
                    String procName = rs.getString("PROCEDURE_NAME");
                    if (procName == null || procName.isBlank()) {
                        continue;
                    }
                    ObjectNode item = MAPPER.createObjectNode();
                    item.put("name", procName);
                    item.put("object_type", "PROCEDURE");
                    putNullable(item, "schema", schema);
                    putNullable(item, "comment", rs.getString("REMARKS"));
                    result.add(item);
                }
            }
        } catch (SQLException | AbstractMethodError | RuntimeException ignored) {
        }

        Set<String> procedureNames = new HashSet<>();
        for (JsonNode node : result) {
            if ("PROCEDURE".equals(node.path("object_type").asText())) {
                procedureNames.add(node.path("name").asText());
            }
        }
        try (ResultSet rs = meta.getFunctions(catalog, schemaPattern, "%")) {
            if (rs != null) {
                while (rs.next()) {
                    String name = rs.getString("FUNCTION_NAME");
                    if (name != null && !name.isBlank() && !procedureNames.contains(name)) {
                        ObjectNode item = MAPPER.createObjectNode();
                        item.put("name", name);
                        item.put("object_type", "FUNCTION");
                        putNullable(item, "schema", schema);
                        putNullable(item, "comment", rs.getString("REMARKS"));
                        result.add(item);
                    }
                }
            }
        } catch (SQLException | AbstractMethodError | RuntimeException ignored) {
        }

        return result;
    }

    private static JsonNode getColumns(JsonNode connection, String database, String schema, String table) throws SQLException {
        return getColumns(openConnection(connection), connection, database, schema, table);
    }

    static JsonNode getColumns(Connection conn, JsonNode connection, String database, String schema, String table) throws SQLException {
        ArrayNode result = MAPPER.createArrayNode();
        JdbcDriverQuirks quirks = driverQuirks(connection);
        if (quirks.useOracleMetadata()) {
            return oracleGetColumns(conn, oracleEffectiveSchema(conn, schema), table);
        }
        String url = jdbcUrl(connection);
        if (isCassandraUrl(url)) {
            String ks = cassandraEffectiveKeyspace(conn, database, schema);
            if (ks != null) {
                ArrayNode live = cassandraGetColumns(conn, ks, table);
                if (live != null && !live.isEmpty()) {
                    return live;
                }
            }
        }
        DatabaseMetaData meta = conn.getMetaData();
        String catalog = metadataCatalog(database, quirks);
        String schemaPattern = resolveSchemaPattern(meta, database, schema, quirks);
        Set<String> primaryKeys = safePrimaryKeys(meta, catalog, schemaPattern, table);
        appendColumns(result, meta, catalog, schemaPattern, table, primaryKeys);
        if (result.isEmpty() && catalog != null) {
            primaryKeys = safePrimaryKeys(meta, null, schemaPattern, table);
            appendColumns(result, meta, null, schemaPattern, table, primaryKeys);
        }
        if (quirks.useCatalogFallbackSql()) {
            mergeShowFullColumnComments(conn, result, schemaPattern, table);
        }
        return result;
    }

    private static boolean isCassandraUrl(String url) {
        return urlMatchesPrefix(url, "jdbc:cassandra:");
    }

    private static String escapeCqlStringLiteral(String value) {
        return value == null ? "" : value.replace("'", "''");
    }

    private static String cassandraEffectiveKeyspace(Connection conn, String database, String schema) {
        String ks = emptyToNull(schema);
        if (ks != null) {
            return ks;
        }
        ks = emptyToNull(database);
        if (ks != null) {
            return ks;
        }
        try {
            return emptyToNull(conn.getSchema());
        } catch (Throwable ignored) {
            return null;
        }
    }

    private static ArrayNode cassandraListTables(Connection conn, String keyspace) {
        String sql = "SELECT table_name FROM system_schema.tables WHERE keyspace_name = '"
            + escapeCqlStringLiteral(keyspace) + "'";
        try (Statement statement = conn.createStatement();
             ResultSet rs = statement.executeQuery(sql)) {
            if (rs == null) {
                return null;
            }
            ArrayNode out = MAPPER.createArrayNode();
            Set<String> seen = new HashSet<>();
            while (rs.next()) {
                String name = safeGetString(rs, "table_name");
                if (name == null || name.isBlank()) {
                    name = rs.getString(1);
                }
                if (name == null || name.isBlank() || !seen.add(name)) {
                    continue;
                }
                ObjectNode item = MAPPER.createObjectNode();
                item.put("name", name);
                item.put("table_type", "TABLE");
                item.putNull("comment");
                out.add(item);
            }
            return out;
        } catch (SQLException | RuntimeException ignored) {
            return null;
        }
    }

    private static int cassandraColumnKindRank(String kind) {
        if (kind == null) {
            return 3;
        }
        return switch (kind.trim().toLowerCase(Locale.ROOT)) {
            case "partition_key" -> 0;
            case "clustering" -> 1;
            case "static" -> 2;
            default -> 3;
        };
    }

    private static ArrayNode cassandraGetColumns(Connection conn, String keyspace, String table) {
        record CassandraCol(String name, String type, String kind, int position) {}
        String sql = "SELECT column_name, type, kind, position FROM system_schema.columns "
            + "WHERE keyspace_name = '" + escapeCqlStringLiteral(keyspace)
            + "' AND table_name = '" + escapeCqlStringLiteral(table) + "'";
        try (Statement statement = conn.createStatement();
             ResultSet rs = statement.executeQuery(sql)) {
            if (rs == null) {
                return null;
            }
            List<CassandraCol> rows = new ArrayList<>();
            while (rs.next()) {
                String name = safeGetString(rs, "column_name");
                if (name == null || name.isBlank()) {
                    name = rs.getString(1);
                }
                if (name == null || name.isBlank()) {
                    continue;
                }
                String type = safeGetString(rs, "type");
                if (type == null) {
                    type = safeGetString(rs, "TYPE");
                }
                String kind = safeGetString(rs, "kind");
                int pos = 0;
                Object posObj = safeGetObject(rs, "position");
                if (posObj instanceof Number n) {
                    pos = n.intValue();
                }
                rows.add(new CassandraCol(name, type == null ? "" : type, kind == null ? "" : kind, pos));
            }
            rows.sort((a, b) -> {
                int rankCmp = Integer.compare(cassandraColumnKindRank(a.kind()), cassandraColumnKindRank(b.kind()));
                if (rankCmp != 0) return rankCmp;
                int posCmp = Integer.compare(a.position(), b.position());
                if (posCmp != 0) return posCmp;
                return a.name().compareToIgnoreCase(b.name());
            });
            ArrayNode out = MAPPER.createArrayNode();
            for (CassandraCol col : rows) {
                boolean isPk = "partition_key".equalsIgnoreCase(col.kind())
                    || "clustering".equalsIgnoreCase(col.kind());
                ObjectNode item = columnNode(out, col.name());
                item.put("data_type", col.type());
                item.put("is_nullable", !isPk);
                item.putNull("column_default");
                item.put("is_primary_key", isPk);
                item.putNull("extra");
                item.putNull("comment");
                item.putNull("numeric_precision");
                item.putNull("numeric_scale");
                item.putNull("character_maximum_length");
            }
            return out;
        } catch (SQLException | RuntimeException ignored) {
            return null;
        }
    }

    private static void appendSchemas(ArrayNode result, ResultSet rs, boolean caseInsensitive) throws SQLException {
        if (rs == null) {
            return;
        }
        while (rs.next()) {
            String schema = rs.getString("TABLE_SCHEM");
            addSchema(result, schema, caseInsensitive);
        }
    }

    private static void addSchema(ArrayNode result, String schema, boolean caseInsensitive) {
        if (schema == null || schema.isBlank()) {
            return;
        }
        String key = schemaKey(schema, caseInsensitive);
        for (int i = 0; i < result.size(); i++) {
            String existing = result.get(i).asText("");
            if (schemaKey(existing, caseInsensitive).equals(key)) {
                if (preferSchemaDisplayName(existing, schema)) {
                    result.set(i, MAPPER.getNodeFactory().textNode(schema));
                }
                return;
            }
        }
        result.add(schema);
    }

    static boolean preferSchemaDisplayName(String existing, String candidate) {
        return isAllUppercaseIdentifier(existing) && !isAllUppercaseIdentifier(candidate);
    }

    private static boolean isAllUppercaseIdentifier(String value) {
        return value != null && value.equals(value.toUpperCase(Locale.ROOT)) && !value.equals(value.toLowerCase(Locale.ROOT));
    }

    private static String schemaKey(String schema, boolean caseInsensitive) {
        return caseInsensitive ? schema.toLowerCase(Locale.ROOT) : schema;
    }

    private static String metadataCatalog(String database, JdbcDriverQuirks quirks) {
        if (quirks.caseInsensitiveSchemaMetadata() || quirks.ignoreCatalogForSchemaMetadata()) {
            return null;
        }
        return emptyToNull(database);
    }

    private static String resolveSchemaPattern(
        DatabaseMetaData meta,
        String database,
        String schema,
        JdbcDriverQuirks quirks
    ) throws SQLException {
        String schemaPattern = emptyToNull(schema);
        if (schemaPattern == null || !quirks.caseInsensitiveSchemaMetadata()) {
            return schemaPattern;
        }
        String resolved = null;
        try {
            resolved = findSchemaPattern(meta, metadataCatalog(database, quirks), schemaPattern);
        } catch (SQLException ignored) {
        }
        if (resolved != null) {
            return resolved;
        }
        resolved = findSchemaPattern(meta, null, schemaPattern);
        return resolved == null ? schemaPattern : resolved;
    }

    private static String findSchemaPattern(DatabaseMetaData meta, String catalog, String schema) throws SQLException {
        try (ResultSet rs = meta.getSchemas(catalog, null)) {
            String fallback = null;
            while (rs.next()) {
                String candidate = rs.getString("TABLE_SCHEM");
                if (candidate == null || candidate.isBlank()) {
                    continue;
                }
                if (candidate.equals(schema)) {
                    return candidate;
                }
                if (candidate.equalsIgnoreCase(schema) && (fallback == null || preferSchemaDisplayName(fallback, candidate))) {
                    fallback = candidate;
                }
            }
            return fallback;
        } catch (SQLFeatureNotSupportedException | UnsupportedOperationException | AbstractMethodError ignored) {
            return null;
        }
    }

    private static void appendTables(
        ArrayNode result,
        DatabaseMetaData meta,
        String catalog,
        String schema,
        String[] types
    ) throws SQLException {
        try (ResultSet rs = meta.getTables(catalog, schema, "%", types)) {
            if (rs == null) {
                return;
            }
            while (rs.next()) {
                String tableName = rs.getString("TABLE_NAME");
                if (tableName == null || tableName.isBlank()) {
                    continue;
                }
                String tableType = rs.getString("TABLE_TYPE");
                ObjectNode item = MAPPER.createObjectNode();
                item.put("name", tableName);
                item.put("table_type", tableType == null ? "TABLE" : tableType);
                putNullable(item, "comment", safeGetString(rs, "REMARKS"));
                result.add(item);
            }
        } catch (SQLFeatureNotSupportedException | UnsupportedOperationException | AbstractMethodError ignored) {
        }
    }

    private static void appendTableObjects(
        ArrayNode result,
        DatabaseMetaData meta,
        String catalog,
        String schemaPattern,
        String schema,
        String[] tableTypes
    ) throws SQLException {
        try (ResultSet rs = meta.getTables(catalog, schemaPattern, "%", tableTypes)) {
            if (rs == null) {
                return;
            }
            while (rs.next()) {
                String tableName = rs.getString("TABLE_NAME");
                if (tableName == null || tableName.isBlank()) {
                    continue;
                }
                String tableType = rs.getString("TABLE_TYPE");
                ObjectNode item = MAPPER.createObjectNode();
                item.put("name", tableName);
                item.put("object_type", tableType == null ? "TABLE" : tableType);
                putNullable(item, "schema", schema);
                putNullable(item, "comment", safeGetString(rs, "REMARKS"));
                result.add(item);
            }
        } catch (SQLFeatureNotSupportedException | UnsupportedOperationException | AbstractMethodError ignored) {
        }
    }

    private static void appendColumns(
        ArrayNode result,
        DatabaseMetaData meta,
        String catalog,
        String schema,
        String table,
        Set<String> primaryKeys
    ) throws SQLException {
        try (ResultSet rs = meta.getColumns(catalog, schema, table, "%")) {
            if (rs == null) {
                return;
            }
            while (rs.next()) {
                String name = rs.getString("COLUMN_NAME");
                if (name == null || name.isBlank()) {
                    continue;
                }
                String typeName = safeGetString(rs, "TYPE_NAME");
                ObjectNode item = columnNode(result, name);
                item.put("data_type", typeName == null ? "" : typeName);
                int nullable = DatabaseMetaData.columnNullable;
                try {
                    nullable = rs.getInt("NULLABLE");
                } catch (SQLException | RuntimeException ignored) {
                }
                item.put("is_nullable", nullable != DatabaseMetaData.columnNoNulls);
                putNullablePreferValue(item, "column_default", safeGetString(rs, "COLUMN_DEF"));
                item.put("is_primary_key", primaryKeys.contains(name));
                item.putNull("extra");
                putNullablePreferValue(item, "comment", safeGetString(rs, "REMARKS"));
                putNullableInt(item, "numeric_precision", safeGetObject(rs, "COLUMN_SIZE"));
                putNullableInt(item, "numeric_scale", safeGetObject(rs, "DECIMAL_DIGITS"));
                putNullableInt(item, "character_maximum_length", safeGetObject(rs, "COLUMN_SIZE"));
            }
        } catch (SQLFeatureNotSupportedException | UnsupportedOperationException | AbstractMethodError ignored) {
        }
    }

    private static String safeGetString(ResultSet rs, String column) {
        try {
            return rs.getString(column);
        } catch (SQLException | RuntimeException ignored) {
            return null;
        }
    }

    private static Object safeGetObject(ResultSet rs, String column) {
        try {
            return rs.getObject(column);
        } catch (SQLException | RuntimeException ignored) {
            return null;
        }
    }

    private static void mergeShowFullColumnComments(Connection conn, ArrayNode result, String schema, String table) {
        String target = qualifiedJdbcTableName(schema, table);
        try (Statement statement = conn.createStatement(); ResultSet rs = statement.executeQuery("SHOW FULL COLUMNS FROM " + target)) {
            int fieldIndex = resultSetColumnIndex(rs, "Field");
            int commentIndex = resultSetColumnIndex(rs, "Comment");
            if (fieldIndex <= 0 || commentIndex <= 0) {
                return;
            }
            while (rs.next()) {
                String name = rs.getString(fieldIndex);
                String comment = rs.getString(commentIndex);
                if (name != null) {
                    putNullablePreferValue(columnNode(result, name), "comment", comment);
                }
            }
        } catch (SQLException | AbstractMethodError ignored) {
        }
    }

    private static String qualifiedJdbcTableName(String schema, String table) {
        String tableName = quoteJdbcIdentifier(table);
        String schemaName = emptyToNull(schema);
        return schemaName == null ? tableName : quoteJdbcIdentifier(schemaName) + "." + tableName;
    }

    private static int resultSetColumnIndex(ResultSet rs, String label) throws SQLException {
        ResultSetMetaData meta = rs.getMetaData();
        for (int i = 1; i <= meta.getColumnCount(); i++) {
            if (label.equalsIgnoreCase(meta.getColumnLabel(i)) || label.equalsIgnoreCase(meta.getColumnName(i))) {
                return i;
            }
        }
        return -1;
    }

    private static void closeSharedConnection() {SessionRuntime.closeAll();}

    private static String driverKey(JsonNode connection) {
        return optionalText(connection, "jdbc_driver_class") + "|" + connection.path("jdbc_driver_paths").toString();
    }

    private static String connectionKey(JsonNode connection) {
        JsonNode urlParamsNode = connection.path("url_params");
        String urlParamsKey = urlParamsNode.isMissingNode() || urlParamsNode.isNull() ? "" : urlParamsNode.toString();
        return optionalText(connection, "connection_string")
            + "|" + urlParamsKey
            + "|" + optionalText(connection, "username")
            + "|" + optionalText(connection, "password")
            + "|" + connection.path("sysdba").asBoolean(false)
            + "|" + connection.path("ssl_reject_unauthorized").asText("");
    }

    private static Set<String> primaryKeys(DatabaseMetaData meta, String database, String schema, String table) throws SQLException {
        Set<String> primaryKeys = new HashSet<>();
        try (ResultSet rs = meta.getPrimaryKeys(emptyToNull(database), emptyToNull(schema), table)) {
            if (rs != null) {
                while (rs.next()) {
                    String col = rs.getString("COLUMN_NAME");
                    if (col != null && !col.isBlank()) {
                        primaryKeys.add(col.trim());
                    }
                }
            }
        } catch (SQLFeatureNotSupportedException | UnsupportedOperationException | AbstractMethodError | NullPointerException ignored) {
        }
        return primaryKeys;
    }

    private static Set<String> safePrimaryKeys(DatabaseMetaData meta, String database, String schema, String table) {
        try {
            return primaryKeys(meta, database, schema, table);
        } catch (SQLException | AbstractMethodError | RuntimeException ignored) {
            return Collections.emptySet();
        }
    }

    // --- Oracle-specific metadata methods ---

    private static boolean isOracleUrl(String url) {
        return url != null && url.regionMatches(true, 0, "jdbc:oracle:", 0, 12);
    }

    static String jdbcUrlWithPasswordKey(String url, String password) {
        if (url == null || password == null || password.isBlank() || !isSqliteUrl(url)) {
            return url;
        }
        if (!urlHasQueryParam(url, "cipher") || urlHasQueryParam(url, "key")) {
            return url;
        }
        return appendJdbcUrlParam(url, "key", password);
    }

    static String jdbcUrl(JsonNode connection) {
        String baseUrl = optionalText(connection, "connection_string");
        String url = appendJdbcUrlParams(baseUrl, connection.path("url_params"));
        url = applyDefaultJdbcUrlParams(url);
        return jdbcUrlWithPasswordKey(url, optionalText(connection, "password"));
    }

    private static String applyDefaultJdbcUrlParams(String url) {
        if (url == null) {
            return null;
        }
        if (urlMatchesPrefix(url, "jdbc:gbasedbt-sqli:")) {
            LinkedHashMap<String, String> defaults = new LinkedHashMap<>();
            if (!urlHasParam(url, "DELIMIDENT")) {
                defaults.put("DELIMIDENT", "y");
            }
            if (!urlHasParam(url, "SQLMODE")) {
                defaults.put("SQLMODE", "gbase");
            }
            if (!defaults.isEmpty()) {
                return appendJdbcUrlParams(url, defaults);
            }
        }
        return url;
    }

    private static boolean isSqliteUrl(String url) {
        return url.regionMatches(true, 0, "jdbc:sqlite:", 0, 12);
    }

    private static boolean urlHasQueryParam(String url, String key) {
        int queryStart = url.indexOf('?');
        if (queryStart < 0) {
            return false;
        }
        int fragmentStart = url.indexOf('#', queryStart + 1);
        String query = fragmentStart < 0 ? url.substring(queryStart + 1) : url.substring(queryStart + 1, fragmentStart);
        for (String part : query.split("[&;]")) {
            int equals = part.indexOf('=');
            String name = equals < 0 ? part : part.substring(0, equals);
            if (name.trim().equalsIgnoreCase(key)) {
                return true;
            }
        }
        return false;
    }

    static boolean urlHasParam(String url, String key) {
        return getUrlParam(url, key) != null;
    }

    static String getUrlParam(String url, String key) {
        if (url == null || key == null || key.isBlank()) {
            return null;
        }
        int queryStart = url.indexOf('?');
        if (queryStart >= 0) {
            int fragmentStart = url.indexOf('#', queryStart + 1);
            String query = fragmentStart < 0 ? url.substring(queryStart + 1) : url.substring(queryStart + 1, fragmentStart);
            for (String part : query.split("[&;]")) {
                int equals = part.indexOf('=');
                String name = equals < 0 ? part : part.substring(0, equals);
                if (name.trim().equalsIgnoreCase(key)) {
                    return equals < 0 ? "" : part.substring(equals + 1).trim();
                }
            }
        }
        int fragmentStart = url.indexOf('#');
        String base = fragmentStart < 0 ? url : url.substring(0, fragmentStart);
        String propsSection = null;
        if (jdbcUrlUsesSemicolonProperties(base)) {
            int semi = base.indexOf(';');
            if (semi >= 0) {
                propsSection = base.substring(semi + 1);
            }
        } else if (jdbcUrlUsesColonProperties(base)) {
            int colon = findColonPropertiesIndex(base);
            if (colon >= 0) {
                propsSection = base.substring(colon + 1);
            } else {
                int semi = base.indexOf(';');
                if (semi >= 0) {
                    propsSection = base.substring(semi + 1);
                }
            }
        }
        if (propsSection == null || propsSection.isBlank()) {
            return null;
        }
        for (String part : propsSection.split("[&;]")) {
            int equals = part.indexOf('=');
            String name = equals < 0 ? part : part.substring(0, equals);
            if (name.trim().equalsIgnoreCase(key)) {
                return equals < 0 ? "" : part.substring(equals + 1).trim();
            }
        }
        return null;
    }

    private static String appendJdbcUrlParam(String url, String key, String value) {
        int fragmentStart = url.indexOf('#');
        String base = fragmentStart < 0 ? url : url.substring(0, fragmentStart);
        String fragment = fragmentStart < 0 ? "" : url.substring(fragmentStart);
        String separator = base.contains("?") ? (base.endsWith("?") || base.endsWith("&") ? "" : "&") : "?";
        String encodedValue = URLEncoder.encode(value, StandardCharsets.UTF_8);
        return base + separator + key + "=" + encodedValue + fragment;
    }

    static String appendJdbcUrlParams(String url, JsonNode urlParamsNode) {
        if (url == null || urlParamsNode == null || urlParamsNode.isMissingNode() || urlParamsNode.isNull()) {
            return url;
        }
        if (urlParamsNode.isObject()) {
            LinkedHashMap<String, String> overrides = new LinkedHashMap<>();
            var fields = urlParamsNode.fields();
            while (fields.hasNext()) {
                var entry = fields.next();
                String k = entry.getKey() == null ? "" : entry.getKey().trim();
                if (k.isEmpty()) {
                    continue;
                }
                JsonNode valNode = entry.getValue();
                String v = valNode == null || valNode.isNull() ? "" : valNode.asText("").trim();
                putCaseInsensitive(overrides, k, v);
            }
            return appendJdbcUrlParams(url, overrides);
        }
        if (urlParamsNode.isTextual()) {
            return appendJdbcUrlParams(url, urlParamsNode.asText());
        }
        return url;
    }

    static String appendJdbcUrlParams(String url, String urlParams) {
        if (url == null || urlParams == null || urlParams.isBlank()) {
            return url;
        }
        String params = urlParams.trim();
        while (params.startsWith("?") || params.startsWith("&") || params.startsWith(";") || params.startsWith(":")) {
            params = params.substring(1).trim();
        }
        if (params.isEmpty()) {
            return url;
        }
        LinkedHashMap<String, String> parsed = parseUrlParamString(params);
        if (parsed.isEmpty()) {
            return url;
        }
        return appendJdbcUrlParams(url, parsed);
    }

    private static String appendJdbcUrlParams(String url, Map<String, String> overrides) {
        if (url == null || overrides == null || overrides.isEmpty()) {
            return url;
        }
        int fragmentStart = url.indexOf('#');
        String base = fragmentStart < 0 ? url : url.substring(0, fragmentStart);
        String fragment = fragmentStart < 0 ? "" : url.substring(fragmentStart);

        if (jdbcUrlUsesSemicolonProperties(base)) {
            int semi = base.indexOf(';');
            String prefix = semi < 0 ? base : base.substring(0, semi);
            String existingRaw = semi < 0 ? "" : base.substring(semi + 1);
            LinkedHashMap<String, String> merged = mergeUrlParams(parseUrlParamString(existingRaw), overrides);
            return prefix + ";" + formatUrlParams(merged, ";") + fragment;
        }

        if (jdbcUrlUsesColonProperties(base)) {
            int propColon = findColonPropertiesIndex(base);
            String prefix;
            String existingRaw;
            String introducer;
            if (propColon >= 0) {
                prefix = base.substring(0, propColon);
                existingRaw = base.substring(propColon + 1);
                introducer = ":";
            } else {
                int schemeEnd = base.indexOf("://");
                int semi = schemeEnd >= 0 ? base.indexOf(';', schemeEnd + 3) : base.indexOf(';');
                if (semi >= 0) {
                    prefix = base.substring(0, semi);
                    existingRaw = base.substring(semi + 1);
                    introducer = ";";
                } else {
                    prefix = base;
                    existingRaw = "";
                    introducer = ":";
                }
            }
            LinkedHashMap<String, String> merged = mergeUrlParams(parseUrlParamString(existingRaw), overrides);
            return prefix + introducer + formatUrlParams(merged, ";") + ";" + fragment;
        }

        int qIdx = base.indexOf('?');
        String prefix = qIdx < 0 ? base : base.substring(0, qIdx);
        String existingRaw = qIdx < 0 ? "" : base.substring(qIdx + 1);
        LinkedHashMap<String, String> merged = mergeUrlParams(parseUrlParamString(existingRaw), overrides);
        return prefix + "?" + formatUrlParams(merged, "&") + fragment;
    }

    private static LinkedHashMap<String, String> parseUrlParamString(String raw) {
        LinkedHashMap<String, String> out = new LinkedHashMap<>();
        if (raw == null || raw.isBlank()) {
            return out;
        }
        for (String part : raw.split("[&;]")) {
            String trimmed = part.trim();
            if (trimmed.isEmpty()) {
                continue;
            }
            int eq = trimmed.indexOf('=');
            if (eq < 0) {
                putCaseInsensitive(out, trimmed, null);
            } else {
                String k = trimmed.substring(0, eq).trim();
                String v = trimmed.substring(eq + 1).trim();
                if (!k.isEmpty()) {
                    putCaseInsensitive(out, k, v);
                }
            }
        }
        return out;
    }

    private static LinkedHashMap<String, String> mergeUrlParams(
        LinkedHashMap<String, String> existing,
        Map<String, String> overrides
    ) {
        LinkedHashMap<String, String> merged = new LinkedHashMap<>(existing);
        for (Map.Entry<String, String> entry : overrides.entrySet()) {
            putCaseInsensitive(merged, entry.getKey(), entry.getValue());
        }
        return merged;
    }

    private static void putCaseInsensitive(LinkedHashMap<String, String> map, String key, String value) {
        String existingKey = null;
        for (String k : map.keySet()) {
            if (k.equalsIgnoreCase(key)) {
                existingKey = k;
                break;
            }
        }
        if (existingKey != null && !existingKey.equals(key)) {
            // Preserve position while updating key spelling and value
            LinkedHashMap<String, String> rebuilt = new LinkedHashMap<>();
            for (Map.Entry<String, String> entry : map.entrySet()) {
                if (entry.getKey().equals(existingKey)) {
                    rebuilt.put(key, value);
                } else {
                    rebuilt.put(entry.getKey(), entry.getValue());
                }
            }
            map.clear();
            map.putAll(rebuilt);
        } else {
            map.put(key, value);
        }
    }

    private static String formatUrlParams(Map<String, String> params, String delimiter) {
        StringBuilder sb = new StringBuilder();
        for (Map.Entry<String, String> entry : params.entrySet()) {
            if (!sb.isEmpty()) {
                sb.append(delimiter);
            }
            sb.append(entry.getKey());
            if (entry.getValue() != null) {
                sb.append('=').append(entry.getValue());
            }
        }
        return sb.toString();
    }

    private static String jdbcUrlParamSeparator(String base) {
        if (jdbcUrlUsesSemicolonProperties(base)) {
            return base.endsWith(";") ? "" : ";";
        }
        if (jdbcUrlUsesColonProperties(base)) {
            if (base.endsWith(":") || base.endsWith(";")) {
                return "";
            }
            return jdbcUrlHasColonProperties(base) ? ";" : ":";
        }
        return base.contains("?") ? (base.endsWith("?") || base.endsWith("&") ? "" : "&") : "?";
    }

    private static boolean jdbcUrlUsesSemicolonProperties(String base) {
        return urlMatchesPrefix(base, "jdbc:sqlserver:")
            || urlMatchesPrefix(base, "jdbc:exa:")
            || urlMatchesPrefix(base, "jdbc:bigquery:")
            || urlMatchesPrefix(base, "jdbc:h2:");
    }

    private static boolean jdbcUrlUsesColonProperties(String base) {
        return urlMatchesPrefix(base, "jdbc:db2:")
            || urlMatchesPrefix(base, "jdbc:informix-sqli:")
            || urlMatchesPrefix(base, "jdbc:gbasedbt-sqli:");
    }

    private static int findColonPropertiesIndex(String base) {
        int schemeEnd = base.indexOf("://");
        if (schemeEnd < 0) {
            return -1;
        }
        int pathStart = base.indexOf('/', schemeEnd + 3);
        if (pathStart >= 0) {
            return base.indexOf(':', pathStart + 1);
        }
        int hostPortColon = base.indexOf(':', schemeEnd + 3);
        if (hostPortColon < 0) {
            return -1;
        }
        return base.indexOf(':', hostPortColon + 1);
    }

    private static boolean jdbcUrlHasColonProperties(String base) {
        return findColonPropertiesIndex(base) >= 0;
    }

    private static String oracleEffectiveSchema(Connection conn, String schema) throws SQLException {
        if (schema != null && !schema.isBlank()) {
            return oracleResolveOwner(conn, schema);
        }
        String username = conn.getMetaData().getUserName();
        return username == null || username.isBlank() ? username : oracleResolveOwner(conn, username);
    }

    private static String oracleResolveOwner(Connection conn, String owner) throws SQLException {
        String exact = oracleFindIdentifier(
            conn,
            "SELECT username FROM all_users WHERE username = ?",
            owner
        );
        if (exact != null) {
            return exact;
        }
        String upper = owner.toUpperCase();
        exact = oracleFindIdentifier(
            conn,
            "SELECT username FROM all_users WHERE username = ?",
            upper
        );
        return exact == null ? owner : exact;
    }

    private static String oracleResolveTable(Connection conn, String owner, String table) throws SQLException {
        String exact = oracleFindIdentifier(
            conn,
            "SELECT table_name FROM all_tab_comments WHERE owner = ? AND table_name = ?",
            owner,
            table
        );
        if (exact != null) {
            return exact;
        }
        String upper = table.toUpperCase();
        exact = oracleFindIdentifier(
            conn,
            "SELECT table_name FROM all_tab_comments WHERE owner = ? AND table_name = ?",
            owner,
            upper
        );
        return exact == null ? table : exact;
    }

    private static String oracleFindIdentifier(Connection conn, String sql, String first) throws SQLException {
        try (PreparedStatement ps = conn.prepareStatement(sql)) {
            ps.setString(1, first);
            try (ResultSet rs = ps.executeQuery()) {
                if (rs.next()) {
                    return rs.getString(1);
                }
            }
        }
        return null;
    }

    private static String oracleFindIdentifier(Connection conn, String sql, String first, String second) throws SQLException {
        try (PreparedStatement ps = conn.prepareStatement(sql)) {
            ps.setString(1, first);
            ps.setString(2, second);
            try (ResultSet rs = ps.executeQuery()) {
                if (rs.next()) {
                    return rs.getString(1);
                }
            }
        }
        return null;
    }

    private static JsonNode oracleListSchemas(Connection conn) throws SQLException {
        ArrayNode result = MAPPER.createArrayNode();
        try (Statement stmt = conn.createStatement();
             ResultSet rs = stmt.executeQuery("SELECT username FROM all_users ORDER BY username")) {
            while (rs.next()) {
                String name = rs.getString(1);
                if (name != null && !name.isBlank()) {
                    result.add(name);
                }
            }
        }
        return result;
    }

    private static JsonNode oracleListTables(Connection conn, String owner) throws SQLException {
        ArrayNode result = MAPPER.createArrayNode();
        String sql =
            "SELECT table_name AS name, 'TABLE' AS table_type, comments " +
            "FROM all_tab_comments WHERE owner = ? AND table_type = 'TABLE' " +
            "UNION ALL " +
            "SELECT table_name AS name, 'VIEW' AS table_type, comments " +
            "FROM all_tab_comments WHERE owner = ? AND table_type = 'VIEW' " +
            "ORDER BY name";
        try (PreparedStatement ps = conn.prepareStatement(sql)) {
            ps.setString(1, owner);
            ps.setString(2, owner);
            try (ResultSet rs = ps.executeQuery()) {
                while (rs.next()) {
                    ObjectNode item = MAPPER.createObjectNode();
                    item.put("name", rs.getString("name"));
                    item.put("table_type", rs.getString("table_type"));
                    putNullable(item, "comment", rs.getString("comments"));
                    result.add(item);
                }
            }
        }
        return result;
    }

    private static JsonNode oracleListObjects(Connection conn, String owner, String schemaLabel) throws SQLException {
        ArrayNode result = MAPPER.createArrayNode();
        String tableSql =
            "SELECT table_name AS name, table_type AS object_type, comments " +
            "FROM all_tab_comments WHERE owner = ? ORDER BY name";
        try (PreparedStatement ps = conn.prepareStatement(tableSql)) {
            ps.setString(1, owner);
            try (ResultSet rs = ps.executeQuery()) {
                while (rs.next()) {
                    ObjectNode item = MAPPER.createObjectNode();
                    item.put("name", rs.getString("name"));
                    item.put("object_type", rs.getString("object_type"));
                    putNullable(item, "schema", schemaLabel);
                    putNullable(item, "comment", rs.getString("comments"));
                    result.add(item);
                }
            }
        }
        String procSql =
            "SELECT object_name AS name, object_type " +
            "FROM all_procedures WHERE owner = ? AND object_type IN ('PROCEDURE', 'FUNCTION') " +
            "AND procedure_name IS NULL ORDER BY object_name";
        try (PreparedStatement ps = conn.prepareStatement(procSql)) {
            ps.setString(1, owner);
            try (ResultSet rs = ps.executeQuery()) {
                while (rs.next()) {
                    ObjectNode item = MAPPER.createObjectNode();
                    item.put("name", rs.getString("name"));
                    item.put("object_type", rs.getString("object_type"));
                    putNullable(item, "schema", schemaLabel);
                    item.putNull("comment");
                    result.add(item);
                }
            }
        }
        String packageSql =
            "SELECT object_name AS name, CASE object_type WHEN 'PACKAGE BODY' THEN 'PACKAGE_BODY' ELSE object_type END AS object_type " +
            "FROM all_objects WHERE owner = ? AND object_type IN ('PACKAGE', 'PACKAGE BODY') ORDER BY object_type, object_name";
        try (PreparedStatement ps = conn.prepareStatement(packageSql)) {
            ps.setString(1, owner);
            try (ResultSet rs = ps.executeQuery()) {
                while (rs.next()) {
                    ObjectNode item = MAPPER.createObjectNode();
                    item.put("name", rs.getString("name"));
                    item.put("object_type", rs.getString("object_type"));
                    putNullable(item, "schema", schemaLabel);
                    item.putNull("comment");
                    result.add(item);
                }
            }
        }
        return result;
    }

    private static JsonNode getObjectSource(JsonNode connection, String database, String schema, String name, String objectType)
        throws SQLException {
        Connection conn = openConnection(connection);
        if (!driverQuirks(connection).useOracleMetadata()) {
            throw new SQLException("Object source is not supported by this JDBC driver");
        }
        String owner = oracleEffectiveSchema(conn, schema);
        String metadataType = oracleMetadataObjectType(objectType);
        String sql = "SELECT DBMS_METADATA.GET_DDL(?, ?, ?) FROM DUAL";
        try (PreparedStatement ps = conn.prepareStatement(sql)) {
            ps.setString(1, metadataType);
            ps.setString(2, name);
            ps.setString(3, owner);
            try (ResultSet rs = ps.executeQuery()) {
                if (!rs.next()) {
                    throw new SQLException("Object source not found");
                }
                ObjectNode item = MAPPER.createObjectNode();
                item.put("name", name);
                item.put("object_type", objectType);
                putNullable(item, "schema", owner);
                putNullable(item, "source", rs.getString(1));
                return item;
            }
        }
    }

    private static String oracleMetadataObjectType(String objectType) {
        String normalized = objectType == null ? "" : objectType.trim().toUpperCase().replace(' ', '_');
        return switch (normalized) {
            case "VIEW" -> "VIEW";
            case "PROCEDURE" -> "PROCEDURE";
            case "FUNCTION" -> "FUNCTION";
            case "PACKAGE" -> "PACKAGE";
            case "PACKAGE_BODY" -> "PACKAGE_BODY";
            default -> normalized;
        };
    }

    private static JsonNode oracleGetColumns(Connection conn, String owner, String table) throws SQLException {
        ArrayNode result = MAPPER.createArrayNode();
        String resolvedTable = oracleResolveTable(conn, owner, table);
        Set<String> pks = oraclePrimaryKeys(conn, owner, resolvedTable);
        // data_default is a LONG column — it must be read first in JDBC, before any other
        // column, otherwise the data is truncated. We put it at position 1 for this reason.
        String sql =
            "SELECT c.data_default, c.column_name, c.data_type, c.nullable, " +
            "c.data_precision, c.data_scale, c.char_length, cc.comments " +
            "FROM all_tab_columns c " +
            "LEFT JOIN all_col_comments cc ON cc.owner = c.owner AND cc.table_name = c.table_name AND cc.column_name = c.column_name " +
            "WHERE c.owner = ? AND c.table_name = ? ORDER BY c.column_id";
        try (PreparedStatement ps = conn.prepareStatement(sql)) {
            ps.setString(1, owner);
            ps.setString(2, resolvedTable);
            try (ResultSet rs = ps.executeQuery()) {
                while (rs.next()) {
                    // data_default is a LONG — read it first, before all other columns.
                    String dataDefault = rs.getString("data_default");
                    String name = rs.getString("column_name");
                    ObjectNode item = columnNode(result, name);
                    item.put("data_type", rs.getString("data_type"));
                    item.put("is_nullable", !"N".equals(rs.getString("nullable")));
                    putNullablePreferValue(item, "column_default", dataDefault);
                    item.put("is_primary_key", pks.contains(name));
                    item.putNull("extra");
                    putNullablePreferValue(item, "comment", rs.getString("comments"));
                    putNullableInt(item, "numeric_precision", rs.getObject("data_precision"));
                    putNullableInt(item, "numeric_scale", rs.getObject("data_scale"));
                    putNullableInt(item, "character_maximum_length", rs.getObject("char_length"));
                }
            }
        }
        return result;
    }

    private static Set<String> oraclePrimaryKeys(Connection conn, String owner, String table) throws SQLException {
        Set<String> keys = new HashSet<>();
        String sql =
            "SELECT cols.column_name FROM all_constraints cons " +
            "JOIN all_cons_columns cols ON cons.constraint_name = cols.constraint_name AND cons.owner = cols.owner " +
            "WHERE cons.constraint_type = 'P' AND cons.owner = ? AND cons.table_name = ?";
        try (PreparedStatement ps = conn.prepareStatement(sql)) {
            ps.setString(1, owner);
            ps.setString(2, table);
            try (ResultSet rs = ps.executeQuery()) {
                while (rs.next()) {
                    keys.add(rs.getString("column_name"));
                }
            }
        }
        return keys;
    }

    // --- WU-09: Triggers, Constraints, Native Table DDL, and Extended Objects (Oracle / DM / DB2 / H2) ---

    private static boolean isDmUrl(String url) {
        return url != null && url.regionMatches(true, 0, "jdbc:dm:", 0, 8);
    }

    private static boolean isDb2Url(String url) {
        return url != null && url.regionMatches(true, 0, "jdbc:db2:", 0, 9);
    }

    private static boolean isH2Url(String url) {
        return url != null && url.regionMatches(true, 0, "jdbc:h2:", 0, 8);
    }

    private static String quoteAnsiIdentifier(String identifier) {
        return "\"" + identifier.replace("\"", "\"\"") + "\"";
    }

    private static String normalizeTriggerTiming(String raw) {
        if (raw == null || raw.isBlank()) return null;
        String upper = raw.trim().toUpperCase(Locale.ROOT);
        if (upper.contains("INSTEAD") || upper.equals("I")) return "INSTEAD OF";
        if (upper.contains("BEFORE") || upper.equals("B")) return "BEFORE";
        if (upper.contains("AFTER") || upper.equals("A")) return "AFTER";
        return upper;
    }

    private static String normalizeDb2TriggerEvent(String raw) {
        if (raw == null || raw.isBlank()) return null;
        return switch (raw.trim().toUpperCase(Locale.ROOT)) {
            case "I" -> "INSERT";
            case "U" -> "UPDATE";
            case "D" -> "DELETE";
            default -> raw.trim().toUpperCase(Locale.ROOT);
        };
    }

    private static JsonNode getTriggers(JsonNode connection, String database, String schema, String table) throws SQLException {
        Connection conn = openConnection(connection);
        String url = jdbcUrl(connection);
        JdbcDriverQuirks quirks = driverQuirks(connection);
        ArrayNode result = MAPPER.createArrayNode();

        if (quirks.useOracleMetadata()) {
            String owner = oracleEffectiveSchema(conn, schema);
            String resolvedTable = oracleResolveTable(conn, owner, table);
            String sql =
                "SELECT TRIGGER_NAME, TRIGGER_TYPE, TRIGGERING_EVENT " +
                "FROM ALL_TRIGGERS WHERE TABLE_OWNER = ? AND TABLE_NAME = ? ORDER BY TRIGGER_NAME";
            try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, sql)) {
                ps.setString(1, owner);
                ps.setString(2, resolvedTable);
                try (ResultSet rs = ps.executeQuery()) {
                    while (rs.next()) {
                        ObjectNode item = result.addObject();
                        item.put("name", rs.getString(1));
                        putNullable(item, "timing", normalizeTriggerTiming(rs.getString(2)));
                        putNullable(item, "event", emptyToNull(rs.getString(3)));
                    }
                }
            } catch (SQLException ignored) {
            }
            return result;
        }

        if (isDb2Url(url)) {
            String effectiveSchema = emptyToNull(schema);
            if (effectiveSchema == null) {
                try { effectiveSchema = conn.getSchema(); } catch (Throwable ignored) {}
            }
            String sql =
                "SELECT TRIGNAME, TRIGTIME, TRIGEVENT " +
                "FROM SYSCAT.TRIGGERS WHERE TABSCHEMA = ? AND TABNAME = ? ORDER BY TRIGNAME";
            try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, sql)) {
                ps.setString(1, effectiveSchema == null ? "" : effectiveSchema.trim());
                ps.setString(2, table);
                try (ResultSet rs = ps.executeQuery()) {
                    while (rs.next()) {
                        ObjectNode item = result.addObject();
                        item.put("name", trimToEmpty(rs.getString(1)));
                        putNullable(item, "timing", normalizeTriggerTiming(rs.getString(2)));
                        putNullable(item, "event", normalizeDb2TriggerEvent(rs.getString(3)));
                    }
                }
            } catch (SQLException ignored) {
            }
            return result;
        }

        if (isH2Url(url)) {
            String effectiveSchema = emptyToNull(schema);
            if (effectiveSchema == null) effectiveSchema = "PUBLIC";
            // H2 2.x follows SQL:2016 INFORMATION_SCHEMA.TRIGGERS (EVENT_OBJECT_SCHEMA / EVENT_OBJECT_TABLE / ACTION_TIMING / EVENT_MANIPULATION).
            String h2v2Sql =
                "SELECT TRIGGER_NAME, ACTION_TIMING, EVENT_MANIPULATION " +
                "FROM INFORMATION_SCHEMA.TRIGGERS " +
                "WHERE EVENT_OBJECT_SCHEMA = ? AND EVENT_OBJECT_TABLE = ? ORDER BY TRIGGER_NAME";
            try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, h2v2Sql)) {
                ps.setString(1, effectiveSchema);
                ps.setString(2, table);
                try (ResultSet rs = ps.executeQuery()) {
                    while (rs.next()) {
                        ObjectNode item = result.addObject();
                        item.put("name", rs.getString(1));
                        putNullable(item, "timing", normalizeTriggerTiming(rs.getString(2)));
                        putNullable(item, "event", emptyToNull(rs.getString(3)));
                    }
                }
                return result;
            } catch (SQLException ignoredV2) {
                // Legacy H2 1.x fallback
                String h2v1Sql =
                    "SELECT TRIGGER_NAME, TRIGGER_TYPE, IS_BEFORE " +
                    "FROM INFORMATION_SCHEMA.TRIGGERS " +
                    "WHERE TRIGGER_SCHEMA = ? AND TABLE_NAME = ? ORDER BY TRIGGER_NAME";
                try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, h2v1Sql)) {
                    ps.setString(1, effectiveSchema);
                    ps.setString(2, table);
                    try (ResultSet rs = ps.executeQuery()) {
                        while (rs.next()) {
                            ObjectNode item = result.addObject();
                            item.put("name", rs.getString(1));
                            String eventType = emptyToNull(rs.getString(2));
                            boolean isBefore = false;
                            try { isBefore = rs.getBoolean(3); } catch (SQLException ignored) {}
                            item.put("timing", isBefore ? "BEFORE" : "AFTER");
                            putNullable(item, "event", eventType);
                        }
                    }
                } catch (SQLException ignored) {
                }
            }
            return result;
        }

        // Generic ANSI INFORMATION_SCHEMA.TRIGGERS fallback
        String effectiveSchema = resolveSchemaPattern(conn.getMetaData(), database, schema, quirks);
        String sql =
            "SELECT TRIGGER_NAME, ACTION_TIMING, EVENT_MANIPULATION " +
            "FROM INFORMATION_SCHEMA.TRIGGERS " +
            "WHERE (? IS NULL OR EVENT_OBJECT_SCHEMA = ?) AND EVENT_OBJECT_TABLE = ? " +
            "ORDER BY TRIGGER_NAME";
        try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, sql)) {
            ps.setString(1, effectiveSchema);
            ps.setString(2, effectiveSchema);
            ps.setString(3, table);
            try (ResultSet rs = ps.executeQuery()) {
                while (rs.next()) {
                    ObjectNode item = result.addObject();
                    item.put("name", rs.getString(1));
                    putNullable(item, "timing", normalizeTriggerTiming(rs.getString(2)));
                    putNullable(item, "event", emptyToNull(rs.getString(3)));
                }
            }
        } catch (SQLException ignored) {
        }
        return result;
    }

    private static JsonNode getConstraints(JsonNode connection, String database, String schema, String table) throws SQLException {
        Connection conn = openConnection(connection);
        String url = jdbcUrl(connection);
        JdbcDriverQuirks quirks = driverQuirks(connection);
        ArrayNode result = MAPPER.createArrayNode();

        if (quirks.useOracleMetadata()) {
            String owner = oracleEffectiveSchema(conn, schema);
            String resolvedTable = oracleResolveTable(conn, owner, table);
            Map<String, List<String>> colsByConstraint = new LinkedHashMap<>();
            String colSql =
                "SELECT CONSTRAINT_NAME, COLUMN_NAME FROM ALL_CONS_COLUMNS " +
                "WHERE OWNER = ? AND TABLE_NAME = ? ORDER BY CONSTRAINT_NAME, POSITION";
            try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, colSql)) {
                ps.setString(1, owner);
                ps.setString(2, resolvedTable);
                try (ResultSet rs = ps.executeQuery()) {
                    while (rs.next()) {
                        colsByConstraint
                            .computeIfAbsent(rs.getString(1), k -> new ArrayList<>())
                            .add(rs.getString(2));
                    }
                }
            } catch (SQLException ignored) {
            }
            // SEARCH_CONDITION is LONG in Oracle — select it first!
            String sql =
                "SELECT SEARCH_CONDITION, CONSTRAINT_NAME, CONSTRAINT_TYPE, STATUS " +
                "FROM ALL_CONSTRAINTS WHERE OWNER = ? AND TABLE_NAME = ? " +
                "AND CONSTRAINT_TYPE IN ('C', 'U', 'P') ORDER BY CONSTRAINT_NAME";
            try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, sql)) {
                ps.setString(1, owner);
                ps.setString(2, resolvedTable);
                try (ResultSet rs = ps.executeQuery()) {
                    while (rs.next()) {
                        String searchCond = rs.getString(1);
                        String name = rs.getString(2);
                        String typeCode = rs.getString(3);
                        String status = rs.getString(4);
                        String kind = switch (typeCode == null ? "" : typeCode.trim().toUpperCase(Locale.ROOT)) {
                            case "C" -> "CHECK";
                            case "U" -> "UNIQUE";
                            case "P" -> "PRIMARY KEY";
                            default -> typeCode == null ? "CHECK" : typeCode;
                        };
                        List<String> cols = colsByConstraint.getOrDefault(name, List.of());
                        String expr = searchCond != null && !searchCond.isBlank()
                            ? searchCond.trim()
                            : (cols.isEmpty() ? "" : "(" + String.join(", ", cols) + ")");
                        ObjectNode item = result.addObject();
                        item.put("name", name);
                        item.put("kind", kind);
                        item.put("expression", expr);
                        ArrayNode colsNode = item.putArray("columns");
                        cols.forEach(colsNode::add);
                        item.put("enforced", !"DISABLED".equalsIgnoreCase(status));
                    }
                }
            } catch (SQLException ignored) {
            }
            return result;
        }

        if (isDb2Url(url)) {
            String effectiveSchema = emptyToNull(schema);
            if (effectiveSchema == null) {
                try { effectiveSchema = conn.getSchema(); } catch (Throwable ignored) {}
            }
            Map<String, List<String>> colsByConstraint = new LinkedHashMap<>();
            String colSql =
                "SELECT CONSTNAME, COLNAME FROM SYSCAT.KEYCOLUSE " +
                "WHERE TABSCHEMA = ? AND TABNAME = ? ORDER BY CONSTNAME, COLSEQ";
            try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, colSql)) {
                ps.setString(1, effectiveSchema == null ? "" : effectiveSchema.trim());
                ps.setString(2, table);
                try (ResultSet rs = ps.executeQuery()) {
                    while (rs.next()) {
                        String cname = trimToEmpty(rs.getString(1));
                        String col = trimToEmpty(rs.getString(2));
                        if (!cname.isEmpty() && !col.isEmpty()) {
                            colsByConstraint
                                .computeIfAbsent(cname, k -> new ArrayList<>())
                                .add(col);
                        }
                    }
                }
            } catch (SQLException ignored) {
            }
            String sql =
                "SELECT tc.CONSTNAME, tc.TYPE, ck.TEXT, tc.ENFORCED " +
                "FROM SYSCAT.TABCONST tc " +
                "LEFT JOIN SYSCAT.CHECKS ck ON ck.TABSCHEMA = tc.TABSCHEMA AND ck.TABNAME = tc.TABNAME AND ck.CONSTNAME = tc.CONSTNAME " +
                "WHERE tc.TABSCHEMA = ? AND tc.TABNAME = ? AND tc.TYPE IN ('K', 'U', 'P') ORDER BY tc.CONSTNAME";
            try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, sql)) {
                ps.setString(1, effectiveSchema == null ? "" : effectiveSchema.trim());
                ps.setString(2, table);
                try (ResultSet rs = ps.executeQuery()) {
                    while (rs.next()) {
                        String name = trimToEmpty(rs.getString(1));
                        String typeCode = trimToEmpty(rs.getString(2)).toUpperCase(Locale.ROOT);
                        String text = rs.getString(3);
                        String enforced = rs.getString(4);
                        String kind = switch (typeCode) {
                            case "K" -> "CHECK";
                            case "U" -> "UNIQUE";
                            case "P" -> "PRIMARY KEY";
                            default -> typeCode;
                        };
                        List<String> cols = colsByConstraint.getOrDefault(name, List.of());
                        String expr = text != null && !text.isBlank()
                            ? text.trim()
                            : (cols.isEmpty() ? "" : "(" + String.join(", ", cols) + ")");
                        ObjectNode item = result.addObject();
                        item.put("name", name);
                        item.put("kind", kind);
                        item.put("expression", expr);
                        ArrayNode colsNode = item.putArray("columns");
                        cols.forEach(colsNode::add);
                        item.put("enforced", !"N".equalsIgnoreCase(enforced));
                    }
                }
            } catch (SQLException ignored) {
            }
            return result;
        }

        // H2 & generic ANSI SQL INFORMATION_SCHEMA.TABLE_CONSTRAINTS + CHECK_CONSTRAINTS + KEY_COLUMN_USAGE
        String effectiveSchema = isH2Url(url)
            ? (emptyToNull(schema) == null ? "PUBLIC" : schema)
            : resolveSchemaPattern(conn.getMetaData(), database, schema, quirks);

        Map<String, List<String>> colsByConstraint = new LinkedHashMap<>();
        String kcuSql =
            "SELECT CONSTRAINT_NAME, COLUMN_NAME FROM INFORMATION_SCHEMA.KEY_COLUMN_USAGE " +
            "WHERE (? IS NULL OR TABLE_SCHEMA = ?) AND TABLE_NAME = ? ORDER BY CONSTRAINT_NAME, ORDINAL_POSITION";
        try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, kcuSql)) {
            ps.setString(1, effectiveSchema);
            ps.setString(2, effectiveSchema);
            ps.setString(3, table);
            try (ResultSet rs = ps.executeQuery()) {
                while (rs.next()) {
                    colsByConstraint
                        .computeIfAbsent(rs.getString(1), k -> new ArrayList<>())
                        .add(rs.getString(2));
                }
            }
        } catch (SQLException ignored) {
        }

        String tcSql =
            "SELECT tc.CONSTRAINT_NAME, tc.CONSTRAINT_TYPE, cc.CHECK_CLAUSE " +
            "FROM INFORMATION_SCHEMA.TABLE_CONSTRAINTS tc " +
            "LEFT JOIN INFORMATION_SCHEMA.CHECK_CONSTRAINTS cc " +
            "  ON cc.CONSTRAINT_SCHEMA = tc.CONSTRAINT_SCHEMA AND cc.CONSTRAINT_NAME = tc.CONSTRAINT_NAME " +
            "WHERE (? IS NULL OR tc.TABLE_SCHEMA = ?) AND tc.TABLE_NAME = ? " +
            "  AND tc.CONSTRAINT_TYPE IN ('CHECK', 'UNIQUE', 'PRIMARY KEY') " +
            "ORDER BY tc.CONSTRAINT_NAME";
        try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, tcSql)) {
            ps.setString(1, effectiveSchema);
            ps.setString(2, effectiveSchema);
            ps.setString(3, table);
            try (ResultSet rs = ps.executeQuery()) {
                while (rs.next()) {
                    String name = rs.getString(1);
                    String kind = rs.getString(2);
                    String clause = rs.getString(3);
                    List<String> cols = colsByConstraint.getOrDefault(name, List.of());
                    String expr = clause != null && !clause.isBlank()
                        ? clause.trim()
                        : (cols.isEmpty() ? "" : "(" + String.join(", ", cols) + ")");
                    ObjectNode item = result.addObject();
                    item.put("name", name);
                    item.put("kind", kind);
                    item.put("expression", expr);
                    ArrayNode colsNode = item.putArray("columns");
                    cols.forEach(colsNode::add);
                    item.put("enforced", true);
                }
            }
        } catch (SQLException ignored) {
        }
        return result;
    }

    static String stripOracleStorageClauses(String ddl) {
        if (ddl == null || ddl.isBlank()) return "";
        String cleaned = ddl.trim();
        // Remove Oracle / DM physical storage clauses (table-level and inline USING INDEX storage)
        cleaned = cleaned.replaceAll("(?is)\\s+SEGMENT\\s+CREATION\\s+(IMMEDIATE|DEFERRED)", "");
        cleaned = cleaned.replaceAll("(?is)\\s+PCTFREE\\s+\\d+", "");
        cleaned = cleaned.replaceAll("(?is)\\s+PCTUSED\\s+\\d+", "");
        cleaned = cleaned.replaceAll("(?is)\\s+INITRANS\\s+\\d+", "");
        cleaned = cleaned.replaceAll("(?is)\\s+MAXTRANS\\s+\\d+", "");
        cleaned = cleaned.replaceAll("(?is)\\s+COMPUTE\\s+STATISTICS", "");
        cleaned = cleaned.replaceAll("(?is)\\s+(NO)?COMPRESS(\\s+BASIC|\\s+FOR\\s+\\w+)?", "");
        cleaned = cleaned.replaceAll("(?is)\\s+(NO)?LOGGING", "");
        cleaned = cleaned.replaceAll("(?is)\\s+STORAGE\\s*\\([^)]*\\)", "");
        cleaned = cleaned.replaceAll("(?is)\\s+TABLESPACE\\s+(\"[^\"]+\"|[A-Za-z0-9_$#]+)", "");
        // Remove orphaned inline USING INDEX left after stripping its PCTFREE/STORAGE/TABLESPACE options
        cleaned = cleaned.replaceAll(
            "(?is)\\s+USING\\s+INDEX(?=\\s*(?:ENABLE|DISABLE|NOVALIDATE|VALIDATE|RELY|NORELY|,|\\)|;|$))",
            ""
        );
        cleaned = cleaned.replaceAll("[ \\t]{2,}", " ");
        cleaned = cleaned.replaceAll("[ \\t]+\\n", "\n").replaceAll("\\n{3,}", "\n\n").trim();
        return cleaned;
    }

    static String stripH2StorageClauses(String ddl) {
        if (ddl == null || ddl.isBlank()) return "";
        return ddl
            .replaceAll("(?i)\\bCREATE\\s+(CACHED|MEMORY)\\s+TABLE\\b", "CREATE TABLE")
            .trim();
    }

    private static JsonNode getTableDdl(
        JsonNode connection,
        String database,
        String schema,
        String table,
        boolean includeStorage
    ) throws SQLException {
        Connection conn = openConnection(connection);
        String url = jdbcUrl(connection);
        JdbcDriverQuirks quirks = driverQuirks(connection);

        // 1. H2 native DDL via SCRIPT SIMPLE NODATA TABLE <schema>.<table>
        if (isH2Url(url)) {
            String effectiveSchema = emptyToNull(schema);
            if (effectiveSchema == null) effectiveSchema = "PUBLIC";
            String target = quoteAnsiIdentifier(effectiveSchema) + "." + quoteAnsiIdentifier(table);
            StringBuilder ddl = new StringBuilder();
            try (Statement stmt = SessionRuntime.createTrackedStatement(conn);
                 ResultSet rs = stmt.executeQuery("SCRIPT NODATA TABLE " + target)) {
                while (rs.next()) {
                    String line = rs.getString(1);
                    if (line == null || line.isBlank()) continue;
                    String trimmed = line.trim();
                    String upper = trimmed.toUpperCase(Locale.ROOT);
                    if (upper.startsWith("--") || upper.startsWith("SET ")
                        || upper.startsWith("CREATE USER ") || upper.startsWith("CREATE SCHEMA ")
                        || upper.startsWith("CREATE SEQUENCE ")) {
                        continue;
                    }
                    if (!ddl.isEmpty()) ddl.append("\n");
                    ddl.append(trimmed);
                }
            }
            String text = includeStorage ? ddl.toString().trim() : stripH2StorageClauses(ddl.toString());
            ObjectNode res = MAPPER.createObjectNode();
            if (!text.isEmpty()) {
                res.put("source", "native");
                res.put("ddl", text);
                res.putArray("warnings");
                res.put("engine_detail", "H2 SCRIPT NODATA");
                return res;
            }
        }

        // 2. Oracle / DM (达梦) native DDL via DBMS_METADATA.GET_DDL (with DM SP_TABLEDEF fallback)
        if (quirks.useOracleMetadata()) {
            String owner = oracleEffectiveSchema(conn, schema);
            String resolvedTable = oracleResolveTable(conn, owner, table);
            String rawDdl = null;
            String detail = isDmUrl(url) ? "DM DBMS_METADATA" : "DBMS_METADATA.GET_DDL";
            try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, "SELECT DBMS_METADATA.GET_DDL('TABLE', ?, ?) FROM DUAL")) {
                ps.setString(1, resolvedTable);
                ps.setString(2, owner);
                try (ResultSet rs = ps.executeQuery()) {
                    if (rs.next()) {
                        rawDdl = rs.getString(1);
                    }
                }
            } catch (SQLException e) {
                if (isDmUrl(url)) {
                    // DM fallback: SP_TABLEDEF(owner, table) returns DDL rows
                    StringBuilder sb = new StringBuilder();
                    try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, "CALL SP_TABLEDEF(?, ?)")) {
                        ps.setString(1, owner);
                        ps.setString(2, resolvedTable);
                        try (ResultSet rs = ps.executeQuery()) {
                            while (rs.next()) {
                                String part = rs.getString(1);
                                if (part != null) sb.append(part);
                            }
                        }
                        if (!sb.isEmpty()) {
                            rawDdl = sb.toString();
                            detail = "DM SP_TABLEDEF";
                        }
                    } catch (SQLException ignored) {
                    }
                }
            }
            if (rawDdl != null && !rawDdl.isBlank()) {
                String finalDdl = includeStorage ? rawDdl.trim() : stripOracleStorageClauses(rawDdl);
                ObjectNode res = MAPPER.createObjectNode();
                res.put("source", "native");
                res.put("ddl", finalDdl);
                res.putArray("warnings");
                res.put("engine_detail", detail);
                return res;
            }
        }

        // 3. DB2 native catalog assembly (SYSCAT.COLUMNS + SYSCAT.TABLES + SYSCAT.TABCONST/CHECKS)
        if (isDb2Url(url)) {
            String effectiveSchema = emptyToNull(schema);
            if (effectiveSchema == null) {
                try { effectiveSchema = conn.getSchema(); } catch (Throwable ignored) {}
            }
            String s = effectiveSchema == null ? "" : effectiveSchema.trim();
            List<String> colDefs = new ArrayList<>();
            List<String> comments = new ArrayList<>();
            String colSql =
                "SELECT COLNAME, TYPENAME, LENGTH, SCALE, NULLS, DEFAULT, REMARKS " +
                "FROM SYSCAT.COLUMNS WHERE TABSCHEMA = ? AND TABNAME = ? ORDER BY COLNO";
            try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, colSql)) {
                ps.setString(1, s);
                ps.setString(2, table);
                try (ResultSet rs = ps.executeQuery()) {
                    while (rs.next()) {
                        String col = trimToEmpty(rs.getString(1));
                        String ty = trimToEmpty(rs.getString(2));
                        int len = rs.getInt(3);
                        int scale = rs.getInt(4);
                        String nulls = rs.getString(5);
                        String def = rs.getString(6);
                        String rem = rs.getString(7);
                        String typeSpec = ty;
                        if (ty.equalsIgnoreCase("VARCHAR") || ty.equalsIgnoreCase("CHARACTER") || ty.equalsIgnoreCase("CHAR") || ty.equalsIgnoreCase("VARGRAPHIC")) {
                            typeSpec = ty + "(" + len + ")";
                        } else if (ty.equalsIgnoreCase("DECIMAL") || ty.equalsIgnoreCase("NUMERIC")) {
                            typeSpec = ty + "(" + len + "," + scale + ")";
                        }
                        StringBuilder line = new StringBuilder("  ").append(quoteAnsiIdentifier(col)).append(" ").append(typeSpec);
                        if ("N".equalsIgnoreCase(nulls)) line.append(" NOT NULL");
                        if (def != null && !def.isBlank()) line.append(" DEFAULT ").append(def.trim());
                        colDefs.add(line.toString());
                        if (rem != null && !rem.isBlank()) {
                            comments.add("COMMENT ON COLUMN " + quoteAnsiIdentifier(s) + "." + quoteAnsiIdentifier(table)
                                + "." + quoteAnsiIdentifier(col) + " IS '" + rem.replace("'", "''") + "';");
                        }
                    }
                }
            } catch (SQLException ignored) {
            }
            if (!colDefs.isEmpty()) {
                String tbspace = null;
                String tabRemark = null;
                try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, "SELECT TBSPACE, REMARKS FROM SYSCAT.TABLES WHERE TABSCHEMA = ? AND TABNAME = ?")) {
                    ps.setString(1, s);
                    ps.setString(2, table);
                    try (ResultSet rs = ps.executeQuery()) {
                        if (rs.next()) {
                            tbspace = emptyToNull(rs.getString(1));
                            tabRemark = emptyToNull(rs.getString(2));
                        }
                    }
                } catch (SQLException ignored) {
                }
                StringBuilder sb = new StringBuilder();
                sb.append("CREATE TABLE ").append(quoteAnsiIdentifier(s)).append(".").append(quoteAnsiIdentifier(table)).append(" (\n");
                sb.append(String.join(",\n", colDefs)).append("\n)");
                if (includeStorage && tbspace != null) {
                    sb.append(" IN ").append(quoteAnsiIdentifier(tbspace.trim()));
                }
                sb.append(";");
                if (tabRemark != null) {
                    sb.append("\nCOMMENT ON TABLE ").append(quoteAnsiIdentifier(s)).append(".").append(quoteAnsiIdentifier(table))
                        .append(" IS '").append(tabRemark.replace("'", "''")).append("';");
                }
                for (String c : comments) sb.append("\n").append(c);
                ObjectNode res = MAPPER.createObjectNode();
                res.put("source", "native");
                res.put("ddl", sb.toString());
                res.putArray("warnings");
                res.put("engine_detail", "DB2 SYSCAT");
                return res;
            }
        }

        // 4. Fallback signaling Rust driver to reconstruct from introspected metadata
        ObjectNode fallback = MAPPER.createObjectNode();
        fallback.put("source", "reconstructed");
        fallback.put("ddl", "");
        ArrayNode warnings = fallback.putArray("warnings");
        warnings.add("Native table DDL is not exposed by this JDBC driver; falling back to metadata reconstruction.");
        return fallback;
    }

    private static JsonNode listExtendedObjects(JsonNode connection, String database, String schema) throws SQLException {
        Connection conn = openConnection(connection);
        String url = jdbcUrl(connection);
        JdbcDriverQuirks quirks = driverQuirks(connection);
        ObjectNode out = MAPPER.createObjectNode();
        ArrayNode matViews = out.putArray("materialized_views");
        ArrayNode sequences = out.putArray("sequences");
        ArrayNode customTypes = out.putArray("custom_types");
        out.putArray("extensions");
        out.putArray("rules");
        out.putArray("events");
        ArrayNode synonyms = out.putArray("synonyms");

        if (quirks.useOracleMetadata()) {
            String owner = oracleEffectiveSchema(conn, schema);
            try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, "SELECT MVIEW_NAME FROM ALL_MVIEWS WHERE OWNER = ? ORDER BY MVIEW_NAME")) {
                ps.setString(1, owner);
                try (ResultSet rs = ps.executeQuery()) {
                    while (rs.next()) {
                        ObjectNode n = matViews.addObject();
                        n.put("name", rs.getString(1));
                        n.put("schema", owner);
                    }
                }
            } catch (SQLException ignored) {}
            try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, "SELECT SEQUENCE_NAME, INCREMENT_BY FROM ALL_SEQUENCES WHERE SEQUENCE_OWNER = ? ORDER BY SEQUENCE_NAME")) {
                ps.setString(1, owner);
                try (ResultSet rs = ps.executeQuery()) {
                    while (rs.next()) {
                        ObjectNode n = sequences.addObject();
                        n.put("name", rs.getString(1));
                        n.put("schema", owner);
                        n.put("detail", "increment " + rs.getString(2));
                    }
                }
            } catch (SQLException ignored) {}
            try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, "SELECT TYPE_NAME, TYPECODE FROM ALL_TYPES WHERE OWNER = ? ORDER BY TYPE_NAME")) {
                ps.setString(1, owner);
                try (ResultSet rs = ps.executeQuery()) {
                    while (rs.next()) {
                        ObjectNode n = customTypes.addObject();
                        n.put("name", rs.getString(1));
                        n.put("schema", owner);
                        putNullable(n, "detail", emptyToNull(rs.getString(2)));
                    }
                }
            } catch (SQLException ignored) {}
            try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, "SELECT SYNONYM_NAME, TABLE_OWNER || '.' || TABLE_NAME FROM ALL_SYNONYMS WHERE OWNER = ? ORDER BY SYNONYM_NAME")) {
                ps.setString(1, owner);
                try (ResultSet rs = ps.executeQuery()) {
                    while (rs.next()) {
                        ObjectNode n = synonyms.addObject();
                        n.put("name", rs.getString(1));
                        n.put("schema", owner);
                        putNullable(n, "detail", emptyToNull(rs.getString(2)));
                    }
                }
            } catch (SQLException ignored) {}
            return out;
        }

        if (isDb2Url(url)) {
            String effectiveSchema = emptyToNull(schema);
            if (effectiveSchema == null) {
                try { effectiveSchema = conn.getSchema(); } catch (Throwable ignored) {}
            }
            String s = effectiveSchema == null ? "" : effectiveSchema.trim();
            try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, "SELECT SEQNAME FROM SYSCAT.SEQUENCES WHERE SEQSCHEMA = ? AND SEQTYPE = 'S' ORDER BY SEQNAME")) {
                ps.setString(1, s);
                try (ResultSet rs = ps.executeQuery()) {
                    while (rs.next()) {
                        ObjectNode n = sequences.addObject();
                        n.put("name", rs.getString(1).trim());
                        n.put("schema", s);
                    }
                }
            } catch (SQLException ignored) {}
            try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, "SELECT TABNAME FROM SYSCAT.TABLES WHERE TABSCHEMA = ? AND TYPE = 'S' ORDER BY TABNAME")) {
                ps.setString(1, s);
                try (ResultSet rs = ps.executeQuery()) {
                    while (rs.next()) {
                        ObjectNode n = matViews.addObject();
                        n.put("name", rs.getString(1).trim());
                        n.put("schema", s);
                    }
                }
            } catch (SQLException ignored) {}
            return out;
        }

        // H2 & generic ANSI INFORMATION_SCHEMA.SEQUENCES
        String effectiveSchema = isH2Url(url)
            ? (emptyToNull(schema) == null ? "PUBLIC" : schema)
            : resolveSchemaPattern(conn.getMetaData(), database, schema, quirks);
        String seqSql =
            "SELECT SEQUENCE_NAME, START_VALUE, INCREMENT FROM INFORMATION_SCHEMA.SEQUENCES " +
            "WHERE (? IS NULL OR SEQUENCE_SCHEMA = ?) ORDER BY SEQUENCE_NAME";
        try (PreparedStatement ps = SessionRuntime.prepareTracked(conn, seqSql)) {
            ps.setString(1, effectiveSchema);
            ps.setString(2, effectiveSchema);
            try (ResultSet rs = ps.executeQuery()) {
                while (rs.next()) {
                    ObjectNode n = sequences.addObject();
                    n.put("name", rs.getString(1));
                    putNullable(n, "schema", effectiveSchema);
                    n.put("detail", "start " + rs.getString(2) + ", inc " + rs.getString(3));
                }
            }
        } catch (SQLException ignored) {
        }
        return out;
    }

    private static Object readValue(ResultSet rs, ResultSetMetaData meta, int index) throws SQLException {
        Object value = rs.getObject(index);
        if (value == null) {
            return null;
        }
        if (value instanceof byte[] bytes && "JSON".equalsIgnoreCase(meta.getColumnTypeName(index))) return new String(bytes, StandardCharsets.UTF_8);
        if (value instanceof byte[] bytes) {
            return binaryToHex(bytes);
        }
        if (isBinaryColumn(meta, index)) {
            byte[] bytes = rs.getBytes(index);
            return bytes == null ? null : binaryToHex(bytes);
        }
        if (value instanceof Date || value instanceof Time || value instanceof Timestamp || value instanceof TemporalAccessor) {
            return value.toString();
        }
        if (value instanceof BigDecimal decimal) {
            return decimal.toPlainString();
        }
        if (value instanceof Long number && (number > 9007199254740991L || number < -9007199254740991L)) return number.toString();
        if (value instanceof BigInteger number) return number.toString();
        if (value instanceof Double number && !Double.isFinite(number)) return number.toString();
        if (value instanceof Float number && !Float.isFinite(number)) return number.toString();
        if (value instanceof Number || value instanceof Boolean || value instanceof String) {
            return value;
        }
        return value.toString();
    }

    private static boolean isBinaryColumn(ResultSetMetaData meta, int index) throws SQLException {
        return switch (meta.getColumnType(index)) {
            case Types.BINARY,
                 Types.VARBINARY,
                 Types.LONGVARBINARY,
                 Types.BLOB -> true;
            default -> false;
        };
    }

    private static String binaryToHex(byte[] bytes) {
        StringBuilder out = new StringBuilder(2 + bytes.length * 2);
        out.append("0x");
        for (byte b : bytes) {
            out.append(Character.forDigit((b >> 4) & 0x0f, 16));
            out.append(Character.forDigit(b & 0x0f, 16));
        }
        return out.toString();
    }

    private static void putNullable(ObjectNode node, String field, String value) {
        if (value == null) {
            node.putNull(field);
        } else {
            node.put(field, value);
        }
    }

    private static ObjectNode columnNode(ArrayNode result, String name) {
        for (JsonNode node : result) {
            if (name.equals(node.path("name").asText()) && node instanceof ObjectNode objectNode) {
                return objectNode;
            }
        }
        ObjectNode item = MAPPER.createObjectNode();
        item.put("name", name);
        result.add(item);
        return item;
    }

    private static void putNullablePreferValue(ObjectNode node, String field, String value) {
        if (value == null || value.isBlank()) {
            if (!node.has(field)) {
                node.putNull(field);
            }
            return;
        }
        node.put(field, value);
    }

    private static void putNullableInt(ObjectNode node, String field, Object value) {
        if (value instanceof Number number) {
            node.put(field, number.intValue());
        } else {
            node.putNull(field);
        }
    }

    private static String requireText(JsonNode node, String field) {
        String value = optionalText(node, field);
        if (value == null) {
            throw new IllegalArgumentException(field + " is required.");
        }
        return value;
    }

    private static String optionalText(JsonNode node, String field) {
        JsonNode value = node.path(field);
        if (value.isMissingNode() || value.isNull()) {
            return null;
        }
        String text = value.asText("").trim();
        return text.isEmpty() ? null : text;
    }

    private static int positiveInt(JsonNode node, String field, int defaultValue) {
        return Math.max(1, nonNegativeInt(node, field, defaultValue));
    }

    private static int nonNegativeInt(JsonNode node, String field, int defaultValue) {
        JsonNode value = node.path(field);
        if (value.isMissingNode() || value.isNull()) {
            return defaultValue;
        }
        if (!value.canConvertToInt()) {
            return defaultValue;
        }
        return Math.max(0, value.asInt(defaultValue));
    }

    private static String trimToEmpty(String value) {
        return value == null ? "" : value.trim();
    }

    private static String emptyToNull(String value) {
        return value == null || value.isBlank() ? null : value;
    }

    private static Path expandHome(String path) {
        if (path.equals("~") || path.startsWith("~/")) {
            return Path.of(System.getProperty("user.home") + path.substring(1));
        }
        return Path.of(path);
    }

    private static final class DriverShim implements Driver {
        private final Driver driver;

        private DriverShim(Driver driver) {
            this.driver = driver;
        }

        @Override
        public Connection connect(String url, Properties info) throws SQLException {
            return driver.connect(url, info);
        }

        @Override
        public boolean acceptsURL(String url) throws SQLException {
            return driver.acceptsURL(url);
        }

        @Override
        public DriverPropertyInfo[] getPropertyInfo(String url, Properties info) throws SQLException {
            return driver.getPropertyInfo(url, info);
        }

        @Override
        public int getMajorVersion() {
            return driver.getMajorVersion();
        }

        @Override
        public int getMinorVersion() {
            return driver.getMinorVersion();
        }

        @Override
        public boolean jdbcCompliant() {
            return driver.jdbcCompliant();
        }

        @Override
        public Logger getParentLogger() throws SQLFeatureNotSupportedException {
            return driver.getParentLogger();
        }
    }
}
