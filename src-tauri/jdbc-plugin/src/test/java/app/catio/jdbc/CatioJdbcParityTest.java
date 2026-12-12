package app.catio.jdbc;

import com.fasterxml.jackson.databind.JsonNode;
import com.fasterxml.jackson.databind.ObjectMapper;
import com.fasterxml.jackson.databind.node.ObjectNode;
import org.junit.jupiter.api.AfterEach;
import org.junit.jupiter.api.BeforeEach;
import org.junit.jupiter.api.Test;
import java.lang.reflect.Method;
import java.util.UUID;
import static org.junit.jupiter.api.Assertions.*;

class CatioJdbcParityTest {
    private static final ObjectMapper JSON = new ObjectMapper();
    private ObjectNode connection;
    private Method handle;

    @BeforeEach void setup() throws Exception {
        handle = CatioJdbcPlugin.class.getDeclaredMethod("handleLine", String.class);
        handle.setAccessible(true);
        connection = JSON.createObjectNode();
        connection.put("connection_string", "jdbc:h2:mem:" + UUID.randomUUID());
        connection.put("jdbc_driver_class", "org.h2.Driver");
        connection.put("username", "sa"); connection.put("password", "");
        call("connect", JSON.createObjectNode());
    }
    @AfterEach void close() throws Exception { call("close", JSON.createObjectNode()); }
    private ObjectNode response(String method, ObjectNode args) throws Exception {
        args.set("connection", connection);
        ObjectNode request = JSON.createObjectNode();
        request.put("id", 1); request.put("method", method); request.set("params", args);
        return (ObjectNode) handle.invoke(null, request.toString());
    }
    private JsonNode call(String method, ObjectNode args) throws Exception {
        ObjectNode reply = response(method, args);
        assertFalse(reply.has("error"), () -> reply.path("error").toString());
        return reply.path("result");
    }
    private JsonNode sql(String sql) throws Exception {
        return call("executeQuery", JSON.createObjectNode().put("sql", sql).put("maxRows", 100));
    }

    @Test void actualExecutionContextDoesNotChooseASystemSchema() throws Exception {
        JsonNode context=call("getExecutionContext",JSON.createObjectNode());
        assertEquals("PUBLIC",context.path("default_namespace").asText());
        sql("CREATE SCHEMA WORKSPACE");sql("SET SCHEMA WORKSPACE");
        assertEquals("WORKSPACE",call("getExecutionContext",JSON.createObjectNode()).path("default_namespace").asText());
    }

    @Test void jdbcValuesAndTypesAreLossless() throws Exception {
        JsonNode result = sql("SELECT CAST(9007199254740993 AS BIGINT) AS ID, CAST(12345678901234567890.123456789012 AS DECIMAL(38,12)) AS AMOUNT");
        assertTrue(result.path("rows").get(0).get(0).isTextual(), "unsafe integer must be a string");
        assertEquals("9007199254740993", result.path("rows").get(0).get(0).asText());
        assertEquals("12345678901234567890.123456789012", result.path("rows").get(0).get(1).asText());
        assertEquals(2, result.path("column_types").size());
    }

    @Test void jdbcCursorPagesWithoutShippingTheSkippedRows() throws Exception {
        ObjectNode args = JSON.createObjectNode().put("sql", "SELECT X FROM SYSTEM_RANGE(1,205)").put("maxRows", 100).put("offsetRows", 100);
        JsonNode page = call("executeQuery", args);
        assertEquals(100, page.path("rows").size());
        assertEquals(101, page.path("rows").get(0).get(0).asInt());
        assertTrue(page.path("truncated").asBoolean());
        args.put("offsetRows", 200);
        page = call("executeQuery", args);
        assertEquals(5, page.path("rows").size());
        assertFalse(page.path("truncated").asBoolean());
    }

    @Test void exposesCompositeIndexesAndForeignKeys() throws Exception {
        sql("CREATE TABLE P(ID INT PRIMARY KEY)");
        sql("CREATE TABLE C(ID INT PRIMARY KEY, PID INT, LABEL VARCHAR, CONSTRAINT FK_PARENT FOREIGN KEY(PID) REFERENCES P(ID) ON DELETE CASCADE)");
        sql("CREATE UNIQUE INDEX IX_LABEL_PID ON C(LABEL, PID)");
        ObjectNode params = JSON.createObjectNode().put("schema", "PUBLIC").put("table", "C");
        JsonNode indexes = call("getIndexes", params.deepCopy());
        boolean found = false;
        for (JsonNode index : indexes) if (index.path("name").asText().equals("IX_LABEL_PID")) {
            found = true; assertEquals("LABEL, PID", index.path("columns").asText()); assertTrue(index.path("unique").asBoolean());
        }
        assertTrue(found, "composite index must be present");
        JsonNode keys = call("getForeignKeys", params.deepCopy());
        assertEquals(1, keys.size());
        assertEquals("FK_PARENT", keys.get(0).path("constraint_name").asText());
        assertEquals("CASCADE", keys.get(0).path("on_delete").asText());
        assertEquals("PUBLIC.P.ID", keys.get(0).path("references").asText());
    }

    @Test void compositeForeignKeyKeepsNamespaceAndPairOrder() throws Exception {
        sql("CREATE SCHEMA OTHER");
        sql("CREATE TABLE OTHER.P(B INT, A INT, PRIMARY KEY(B,A))");
        sql("CREATE TABLE C(X INT, Y INT, CONSTRAINT FK_PAIR FOREIGN KEY(X,Y) REFERENCES OTHER.P(B,A))");
        JsonNode keys = call("getForeignKeys", JSON.createObjectNode().put("schema", "PUBLIC").put("table", "C"));
        assertEquals(2, keys.size());
        assertEquals("PUBLIC", keys.get(0).path("from_schema").asText());
        assertEquals("OTHER", keys.get(0).path("ref_schema").asText());
        assertEquals("FK_PAIR", keys.get(0).path("constraint_name").asText());
        assertEquals(1, keys.get(0).path("key_seq").asInt());
        assertEquals("B", keys.get(0).path("ref_column").asText());
        assertEquals(2, keys.get(1).path("key_seq").asInt());
        assertEquals("A", keys.get(1).path("ref_column").asText());
    }

    @Test void failedTransactionCanRollbackWithoutLosingOriginalRows() throws Exception {
        assertTrue(call("testConnection", JSON.createObjectNode()).path("transactions").asBoolean());
        sql("CREATE TABLE T(ID INT PRIMARY KEY, V VARCHAR)");
        sql("INSERT INTO T VALUES(1,'original')");
        call("beginTransaction", JSON.createObjectNode());
        call("executeUpdate", JSON.createObjectNode().put("sql", "UPDATE T SET V='changed' WHERE ID=1"));
        assertTrue(response("executeUpdate", JSON.createObjectNode().put("sql", "INSERT INTO T VALUES(1,'duplicate')")).has("error"));
        call("rollbackTransaction", JSON.createObjectNode());
        assertEquals("original", sql("SELECT V FROM T WHERE ID=1").path("rows").get(0).get(0).asText());
        call("beginTransaction", JSON.createObjectNode());
        call("executeUpdate", JSON.createObjectNode().put("sql", "INSERT INTO T VALUES(2,'committed')"));
        call("commitTransaction", JSON.createObjectNode());
        assertEquals(2, sql("SELECT COUNT(*) FROM T").path("rows").get(0).get(0).asInt());
    }

    @Test void exposesConstraintsTriggersNativeDdlAndExtendedObjects() throws Exception {
        sql("CREATE SEQUENCE SEQ_ORDER_ID START WITH 100 INCREMENT BY 1");
        sql("CREATE TABLE ORDERS_META (" +
            "ID INT PRIMARY KEY, " +
            "CODE VARCHAR(32) NOT NULL, " +
            "AMOUNT DECIMAL(12,2) NOT NULL, " +
            "CONSTRAINT UQ_ORDERS_CODE UNIQUE (CODE), " +
            "CONSTRAINT CHK_ORDERS_AMOUNT CHECK (AMOUNT >= 0))");
        sql("COMMENT ON TABLE ORDERS_META IS 'Orders metadata test table'");
        sql("CREATE TRIGGER TRG_ORDERS_META_INS AFTER INSERT ON ORDERS_META FOR EACH ROW CALL \"app.catio.jdbc.CatioJdbcParityTest$NoopTrigger\"");

        ObjectNode params = JSON.createObjectNode().put("schema", "PUBLIC").put("table", "ORDERS_META");

        JsonNode constraints = call("getConstraints", params.deepCopy());
        assertTrue(constraints.isArray());
        boolean foundCheck = false;
        boolean foundUnique = false;
        for (JsonNode c : constraints) {
            if ("CHK_ORDERS_AMOUNT".equalsIgnoreCase(c.path("name").asText())) {
                foundCheck = true;
                assertEquals("CHECK", c.path("kind").asText().toUpperCase());
                assertTrue(c.path("expression").asText().toUpperCase().contains("AMOUNT"), () -> c.toString());
            }
            if ("UQ_ORDERS_CODE".equalsIgnoreCase(c.path("name").asText())) {
                foundUnique = true;
                assertEquals("UNIQUE", c.path("kind").asText().toUpperCase());
            }
        }
        assertTrue(foundCheck, "CHECK constraint must be returned: " + constraints);
        assertTrue(foundUnique, "UNIQUE constraint must be returned: " + constraints);

        JsonNode triggers = call("getTriggers", params.deepCopy());
        assertTrue(triggers.isArray());
        boolean foundTrigger = false;
        for (JsonNode tr : triggers) {
            if ("TRG_ORDERS_META_INS".equalsIgnoreCase(tr.path("name").asText())) {
                foundTrigger = true;
                assertTrue(tr.path("event").asText().toUpperCase().contains("INSERT"), () -> tr.toString());
            }
        }
        assertTrue(foundTrigger, "trigger must be returned: " + triggers);

        ObjectNode ddlWithStorage = params.deepCopy().put("includeStorage", true);
        JsonNode ddlNative = call("getTableDdl", ddlWithStorage);
        assertEquals("native", ddlNative.path("source").asText());
        String ddlTextWith = ddlNative.path("ddl").asText();
        assertTrue(ddlTextWith.toUpperCase().contains("CREATE") && ddlTextWith.toUpperCase().contains("ORDERS_META"), () -> ddlTextWith);
        assertTrue(ddlTextWith.toUpperCase().contains("AMOUNT") && ddlTextWith.toUpperCase().contains("CHECK"), () -> ddlTextWith);

        ObjectNode ddlNoStorage = params.deepCopy().put("includeStorage", false);
        JsonNode ddlStripped = call("getTableDdl", ddlNoStorage);
        assertEquals("native", ddlStripped.path("source").asText());
        String ddlTextNo = ddlStripped.path("ddl").asText();
        assertFalse(ddlTextNo.toUpperCase().contains("CREATE CACHED TABLE"), () -> ddlTextNo);
        assertFalse(ddlTextNo.toUpperCase().contains("CREATE MEMORY TABLE"), () -> ddlTextNo);

        JsonNode ext = call("listExtendedObjects", JSON.createObjectNode().put("schema", "PUBLIC"));
        assertTrue(ext.path("sequences").isArray());
        boolean foundSeq = false;
        for (JsonNode s : ext.path("sequences")) {
            if ("SEQ_ORDER_ID".equalsIgnoreCase(s.path("name").asText())) foundSeq = true;
        }
        assertTrue(foundSeq, "sequence must be returned: " + ext);
    }

    @Test void stripsOracleAndH2StorageClausesWhenRequested() {
        String oracleDdl = "CREATE TABLE \"HR\".\"EMP\" (\"ID\" NUMBER NOT NULL) SEGMENT CREATION IMMEDIATE PCTFREE 10 INITRANS 1 LOGGING STORAGE(INITIAL 65536 NEXT 1048576) TABLESPACE \"USERS\"";
        String strippedOracle = CatioJdbcPlugin.stripOracleStorageClauses(oracleDdl);
        assertTrue(strippedOracle.contains("CREATE TABLE \"HR\".\"EMP\""));
        assertFalse(strippedOracle.toUpperCase().contains("TABLESPACE"));
        assertFalse(strippedOracle.toUpperCase().contains("STORAGE("));
        assertFalse(strippedOracle.toUpperCase().contains("PCTFREE"));

        String h2Ddl = "CREATE CACHED TABLE \"PUBLIC\".\"T\"(\"ID\" INT PRIMARY KEY);";
        assertEquals("CREATE TABLE \"PUBLIC\".\"T\"(\"ID\" INT PRIMARY KEY);", CatioJdbcPlugin.stripH2StorageClauses(h2Ddl));
    }

    public static final class NoopTrigger implements org.h2.api.Trigger {
        @Override public void init(java.sql.Connection conn, String schemaName, String triggerName, String tableName, boolean before, int type) {}
        @Override public void fire(java.sql.Connection conn, Object[] oldRow, Object[] newRow) {}
        @Override public void close() {}
        @Override public void remove() {}
    }
}
