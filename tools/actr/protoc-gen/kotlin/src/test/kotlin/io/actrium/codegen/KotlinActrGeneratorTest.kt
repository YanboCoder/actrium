package io.actrium.codegen

import com.google.protobuf.DescriptorProtos.MethodDescriptorProto
import com.google.protobuf.DescriptorProtos.DescriptorProto
import com.google.protobuf.DescriptorProtos.FileDescriptorProto
import com.google.protobuf.DescriptorProtos.FileOptions
import com.google.protobuf.DescriptorProtos.MethodOptions
import com.google.protobuf.DescriptorProtos.ServiceDescriptorProto
import com.google.protobuf.UnknownFieldSet
import com.google.protobuf.compiler.PluginProtos.CodeGeneratorRequest
import com.google.protobuf.compiler.PluginProtos.CodeGeneratorResponse
import java.nio.file.Files
import kotlin.test.Test
import kotlin.test.assertContains
import kotlin.test.assertFailsWith
import kotlin.test.assertFalse
import kotlin.test.assertTrue

/** Helper: write a DispatchSpec JSON to a temp file and return the path. */
private fun writeDispatchSpec(routes: List<String>): String {
    val tmp = Files.createTempFile("dispatch-spec", ".json")
    val json = buildString {
        append("{\"schema_version\":\"v1\",\"routes\":[")
        routes.forEachIndexed { i, r ->
            if (i > 0) append(",")
            append(r)
        }
        append("]}")
    }
    Files.writeString(tmp, json)
    tmp.toFile().deleteOnExit()
    return tmp.toAbsolutePath().toString()
}

private fun localRoute(
        routeKey: String,
        protoFile: String,
        protoService: String,
        method: String,
        inputType: String,
        outputType: String,
        replyMode: String = "return",
): String =
        """{"route_key":"$routeKey","proto_file":"$protoFile","proto_service":"$protoService","method":"$method","input_type":"$inputType","output_type":"$outputType","payload_type":"rpcReliable","reply_mode":"$replyMode"}"""

private fun remoteRoute(
        routeKey: String,
        protoFile: String,
        protoService: String,
        method: String,
        inputType: String,
        outputType: String,
        dependencyAlias: String,
        payloadType: String = "rpcReliable",
): String =
        """{"route_key":"$routeKey","proto_file":"$protoFile","proto_service":"$protoService","method":"$method","input_type":"$inputType","output_type":"$outputType","payload_type":"$payloadType","reply_mode":"return","dependency_alias":"$dependencyAlias"}"""

class KotlinActrGeneratorTest {
    @Test
    fun dispatchSpecRejectsUnsupportedSchemaAndInvalidRoutes() {
        assertFailsWith<IllegalArgumentException> {
            DispatchSpec.fromJson("""{"schema_version":"v2","routes":[]}""")
        }

        val route =
                remoteRoute(
                        "echo.Echo.Call",
                        "remote/echo/echo.proto",
                        "echo.Echo",
                        "Call",
                        "echo.Request",
                        "echo.Response",
                        "echo",
                )
        assertFailsWith<IllegalArgumentException> {
            DispatchSpec.fromJson(
                    """{"schema_version":"v1","routes":[$route,$route]}"""
            )
        }

        val emptyAliasRoute =
                remoteRoute(
                        "echo.Echo.Call",
                        "remote/echo/echo.proto",
                        "echo.Echo",
                        "Call",
                        "echo.Request",
                        "echo.Response",
                        " ",
                )
        assertFailsWith<IllegalArgumentException> {
            DispatchSpec.fromJson(
                    """{"schema_version":"v1","routes":[$emptyAliasRoute]}"""
            )
        }
    }

    @Test
    fun generatedTypeReferencesAreQualifiedByOwnerOuterClass() {
        val methods =
                listOf(
                        MethodDescriptorProto.newBuilder()
                                .setName("Call")
                                .setInputType(".ask.Request")
                                .setOutputType(".reply.Response")
                                .build()
                )
        val typeOwner =
                mapOf(
                        "ask.Request" to TypeOwner("ask", "ask.proto"),
                        "reply.Response" to TypeOwner("reply", "reply.proto"),
                )

        val generated =
                KotlinActrGenerator(
                                packageName = "local",
                                serviceName = "LocalService",
                                methods = methods,
                                params = mapOf("kotlin_package" to "local.generated"),
                                protoFileName = "local.proto",
                                typeOwner = typeOwner,
                        )
                        .generate()
                        .content

        assertFalse(
                generated.contains("import ask.Ask.*"),
                "generated code should not wildcard-import owner classes:\n$generated",
        )
        assertContains(
                generated,
                "suspend fun call(request: ask.Ask.Request, ctx: ActrContext): reply.Reply.Response",
        )
        assertFalse(
                generated.contains("ServiceDispatcher"),
                "per-service dispatchers must not be generated:\n$generated",
        )
    }

    @Test
    fun generatedRpcContractsIncludePayloadTypeAndCodecs() {
        val methods =
                listOf(
                        MethodDescriptorProto.newBuilder()
                                .setName("Echo")
                                .setInputType(".echo.EchoRequest")
                                .setOutputType(".echo.EchoResponse")
                                .build(),
                        MethodDescriptorProto.newBuilder()
                                .setName("Signal")
                                .setInputType(".echo.SignalRequest")
                                .setOutputType(".echo.SignalResponse")
                                .setOptions(payloadTypeOption(1))
                                .build(),
                )
        val typeOwner =
                mapOf(
                        "echo.EchoRequest" to TypeOwner("echo", "echo.proto"),
                        "echo.EchoResponse" to TypeOwner("echo", "echo.proto"),
                        "echo.SignalRequest" to TypeOwner("echo", "echo.proto"),
                        "echo.SignalResponse" to TypeOwner("echo", "echo.proto"),
                )

        val generated =
                KotlinActrGenerator(
                                packageName = "echo",
                                serviceName = "EchoService",
                                methods = methods,
                                params = mapOf("kotlin_package" to "echo.generated"),
                                protoFileName = "echo.proto",
                                typeOwner = typeOwner,
                        )
                        .generate()
                        .content

        assertContains(generated, "import io.actrium.actr.PayloadType")
        assertContains(generated, "import io.actrium.actr.dsl.RpcRequest")
        assertContains(
                generated,
                "object EchoEchoRpc : RpcRequest<echo.Echo.EchoRequest, echo.Echo.EchoResponse>",
        )
        assertContains(generated, "override val routeKey: String = \"echo.EchoService.Echo\"")
        assertContains(generated, "override val payloadType: PayloadType = PayloadType.RPC_RELIABLE")
        assertContains(
                generated,
                "override fun serializeRequest(request: echo.Echo.EchoRequest): ByteArray = request.toByteArray()",
        )
        assertContains(
                generated,
                "override fun deserializeResponse(bytes: ByteArray): echo.Echo.EchoResponse = echo.Echo.EchoResponse.parseFrom(bytes)",
        )
        assertContains(
                generated,
                "object EchoSignalRpc : RpcRequest<echo.Echo.SignalRequest, echo.Echo.SignalResponse>",
        )
        assertContains(generated, "override val payloadType: PayloadType = PayloadType.RPC_SIGNAL")
    }

    @Test
    fun explicitRpcContractsReceiveReplyHandle() {
        val methods =
                listOf(
                        MethodDescriptorProto.newBuilder()
                                .setName("Transcode")
                                .setInputType(".echo.Request")
                                .setOutputType(".echo.Response")
                                .setOptions(replyModeOption(1))
                                .build()
                )
        val typeOwner =
                mapOf(
                        "echo.Request" to TypeOwner("echo", "echo.proto"),
                        "echo.Response" to TypeOwner("echo", "echo.proto"),
                )

        val generated =
                KotlinActrGenerator(
                                packageName = "echo",
                                serviceName = "EchoService",
                                methods = methods,
                                params = mapOf("kotlin_package" to "echo.generated"),
                                protoFileName = "echo.proto",
                                typeOwner = typeOwner,
                        )
                        .generate()
                        .content

        assertContains(generated, "import io.actrium.actr.dsl.Reply")
        assertContains(
                generated,
                "suspend fun transcode(request: echo.Echo.Request, ctx: ActrContext, reply: Reply<echo.Echo.Response>): Unit",
        )
    }

    @Test
    fun explicitDispatcherClaimsReplyBoundaryBeforeInvokingHandler() {
        val specPath =
                writeDispatchSpec(
                        listOf(
                                localRoute(
                                        "echo.EchoService.Transcode",
                                        "echo.proto",
                                        "echo.EchoService",
                                        "Transcode",
                                        "echo.Request",
                                        "echo.Response",
                                        replyMode = "explicit",
                                )
                        )
                )
        val request =
                CodeGeneratorRequest.newBuilder()
                        .addFileToGenerate("echo.proto")
                        .setParameter("dispatch_spec=$specPath")
                        .addProtoFile(
                                FileDescriptorProto.newBuilder()
                                        .setName("echo.proto")
                                        .setPackage("echo")
                                        .addMessageType(DescriptorProto.newBuilder().setName("Request"))
                                        .addMessageType(DescriptorProto.newBuilder().setName("Response"))
                                        .addService(
                                                ServiceDescriptorProto.newBuilder()
                                                        .setName("EchoService")
                                                        .addMethod(
                                                                MethodDescriptorProto.newBuilder()
                                                                        .setName("Transcode")
                                                                        .setInputType(".echo.Request")
                                                                        .setOutputType(".echo.Response")
                                                        )
                                        )
                        )
                        .build()

        val dispatcher =
                generateCode(request).fileList.single { it.name == "actr_dispatch.kt" }.content
        val claim = dispatcher.indexOf("ctx.claimReply()")
        val invoke = dispatcher.indexOf("handler.transcode(request, ctx, reply)")

        assertTrue(
                claim >= 0 && invoke > claim,
                "explicit dispatcher must claim reply ownership before invoking user code:\n$dispatcher",
        )
    }

    @Test
    fun generatedRpcContractNamesDoNotCollideWhenMethodStartsWithServiceBase() {
        val methods =
                listOf(
                        MethodDescriptorProto.newBuilder()
                                .setName("Bar")
                                .setInputType(".echo.BarRequest")
                                .setOutputType(".echo.BarResponse")
                                .build(),
                        MethodDescriptorProto.newBuilder()
                                .setName("EchoBar")
                                .setInputType(".echo.EchoBarRequest")
                                .setOutputType(".echo.EchoBarResponse")
                                .build(),
                )
        val typeOwner =
                mapOf(
                        "echo.BarRequest" to TypeOwner("echo", "echo.proto"),
                        "echo.BarResponse" to TypeOwner("echo", "echo.proto"),
                        "echo.EchoBarRequest" to TypeOwner("echo", "echo.proto"),
                        "echo.EchoBarResponse" to TypeOwner("echo", "echo.proto"),
                )

        val generated =
                KotlinActrGenerator(
                                packageName = "echo",
                                serviceName = "EchoService",
                                methods = methods,
                                params = mapOf("kotlin_package" to "echo.generated"),
                                protoFileName = "echo.proto",
                                typeOwner = typeOwner,
                        )
                        .generate()
                        .content

        assertContains(
                generated,
                "object EchoBarRpc : RpcRequest<echo.Echo.BarRequest, echo.Echo.BarResponse>",
        )
        assertContains(
                generated,
                "object EchoEchoBarRpc : RpcRequest<echo.Echo.EchoBarRequest, echo.Echo.EchoBarResponse>",
        )
    }

    @Test
    fun unknownPayloadTypeAnnotationFailsCodegen() {
        val methods =
                listOf(
                        MethodDescriptorProto.newBuilder()
                                .setName("Stream")
                                .setInputType(".echo.StreamRequest")
                                .setOutputType(".echo.StreamResponse")
                                .setServerStreaming(true)
                                .setOptions(payloadTypeOption(5))
                                .build()
                )
        val typeOwner =
                mapOf(
                        "echo.StreamRequest" to TypeOwner("echo", "echo.proto"),
                        "echo.StreamResponse" to TypeOwner("echo", "echo.proto"),
                )

        val error =
                assertFailsWith<IllegalArgumentException> {
                    KotlinActrGenerator(
                                    packageName = "echo",
                                    serviceName = "EchoService",
                                    methods = methods,
                                    params = mapOf("kotlin_package" to "echo.generated"),
                                    protoFileName = "echo.proto",
                                    typeOwner = typeOwner,
                            )
                            .generate()
                }

        assertContains(error.message.orEmpty(), "Unsupported (actr.payload_type) value 5")
    }

    @Test
    fun generateCodeQualifiesImportedAskRpcTypesForDataStreamApp() {
        val specPath = writeDispatchSpec(listOf(
                localRoute("data_stream_app.DataStreamApp.ContinuePromptResultStreams",
                        "data_stream_app.proto", "data_stream_app.DataStreamApp",
                        "ContinuePromptResultStreams",
                        "ask.ContinuePromptResultStreamsRequest",
                        "ask.ContinuePromptResultStreamsResponse")
        ))
        val request =
                CodeGeneratorRequest.newBuilder()
                        .addFileToGenerate("data_stream_app.proto")
                        .setParameter("dispatch_spec=$specPath")
                        .addProtoFile(
                                FileDescriptorProto.newBuilder()
                                        .setName("ask.proto")
                                        .setPackage("ask")
                                        .addMessageType(
                                                DescriptorProto.newBuilder()
                                                        .setName(
                                                                "ContinuePromptResultStreamsRequest"))
                                        .addMessageType(
                                                DescriptorProto.newBuilder()
                                                        .setName(
                                                                "ContinuePromptResultStreamsResponse"))
                        )
                        .addProtoFile(
                                FileDescriptorProto.newBuilder()
                                        .setName("data_stream_app.proto")
                                        .setPackage("data_stream_app")
                                        .addService(
                                                ServiceDescriptorProto.newBuilder()
                                                        .setName("DataStreamApp")
                                                        .addMethod(
                                                                MethodDescriptorProto.newBuilder()
                                                                        .setName(
                                                                                "ContinuePromptResultStreams")
                                                                        .setInputType(
                                                                                ".ask.ContinuePromptResultStreamsRequest")
                                                                        .setOutputType(
                                                                                ".ask.ContinuePromptResultStreamsResponse")
                                                        )
                                        )
                        )
                        .build()

        val response = generateCode(request)
        val generated = actrContent(response)
        val dispatcher = response.fileList.single { it.name == "actr_dispatch.kt" }.content

        assertContains(
                generated,
                "suspend fun continue_prompt_result_streams(request: ask.Ask.ContinuePromptResultStreamsRequest, ctx: ActrContext): ask.Ask.ContinuePromptResultStreamsResponse",
        )
        assertContains(
                dispatcher,
                "val request = ask.Ask.ContinuePromptResultStreamsRequest.parseFrom(payload)",
        )
        assertFalse(
                generated.contains("request: ContinuePromptResultStreamsRequest"),
                "generated code should keep the imported ask owner:\n$generated",
        )
    }

    @Test
    fun generateCodeHonorsJavaPackageOuterClassAndMultipleFiles() {
        val specPath = writeDispatchSpec(listOf(
                localRoute("local.LocalService.Call", "local.proto",
                        "local.LocalService", "Call",
                        "proto.user.v1.Request", "proto.response.v1.Response")
        ))
        val request =
                CodeGeneratorRequest.newBuilder()
                        .addFileToGenerate("local.proto")
                        .setParameter("dispatch_spec=$specPath")
                        .addProtoFile(
                                FileDescriptorProto.newBuilder()
                                        .setName("user_types.proto")
                                        .setPackage("proto.user.v1")
                                        .setOptions(
                                                FileOptions.newBuilder()
                                                        .setJavaPackage("com.example.user.v1")
                                                        .setJavaOuterClassname("UserTypesProto")
                                        )
                                        .addMessageType(
                                                DescriptorProto.newBuilder().setName("Request"))
                        )
                        .addProtoFile(
                                FileDescriptorProto.newBuilder()
                                        .setName("response_types.proto")
                                        .setPackage("proto.response.v1")
                                        .setOptions(
                                                FileOptions.newBuilder()
                                                        .setJavaPackage("com.example.response.v1")
                                                        .setJavaMultipleFiles(true)
                                        )
                                        .addMessageType(
                                                DescriptorProto.newBuilder().setName("Response"))
                        )
                        .addProtoFile(
                                FileDescriptorProto.newBuilder()
                                        .setName("local.proto")
                                        .setPackage("local")
                                        .addService(
                                                ServiceDescriptorProto.newBuilder()
                                                        .setName("LocalService")
                                                        .addMethod(
                                                                MethodDescriptorProto.newBuilder()
                                                                        .setName("Call")
                                                                        .setInputType(
                                                                                ".proto.user.v1.Request")
                                                                        .setOutputType(
                                                                                ".proto.response.v1.Response")
                                                        )
                                        )
                        )
                        .build()

        val response = generateCode(request)
        val generated = actrContent(response)
        val dispatcher = response.fileList.single { it.name == "actr_dispatch.kt" }.content
        val metadata = response.fileList.single { it.name == "actr-gen-meta.json" }.content

        assertContains(generated, "request: com.example.user.v1.UserTypesProto.Request")
        assertContains(generated, "): com.example.response.v1.Response")
        assertContains(
                dispatcher,
                "val request = com.example.user.v1.UserTypesProto.Request.parseFrom(payload)",
        )
        assertContains(metadata, "\"schema_version\": \"v1\"")
        assertContains(metadata, "\"generated_local_routes\"")
        assertContains(metadata, "local.LocalService.Call")
    }

    @Test
    fun generateCodeUsesOuterClassSuffixWhenDefaultOuterClassCollides() {
        val specPath = writeDispatchSpec(listOf(
                localRoute("local.LocalService.Call", "local.proto",
                        "local.LocalService", "Call",
                        "proto.request.v1.Request", "proto.request.v1.Request")
        ))
        val request =
                CodeGeneratorRequest.newBuilder()
                        .addFileToGenerate("local.proto")
                        .setParameter("dispatch_spec=$specPath")
                        .addProtoFile(
                                FileDescriptorProto.newBuilder()
                                        .setName("request.proto")
                                        .setPackage("proto.request.v1")
                                        .setOptions(
                                                FileOptions.newBuilder()
                                                        .setJavaPackage("com.example.request.v1")
                                        )
                                        .addMessageType(
                                                DescriptorProto.newBuilder().setName("Request"))
                        )
                        .addProtoFile(
                                FileDescriptorProto.newBuilder()
                                        .setName("local.proto")
                                        .setPackage("local")
                                        .addService(
                                                ServiceDescriptorProto.newBuilder()
                                                        .setName("LocalService")
                                                        .addMethod(
                                                                MethodDescriptorProto.newBuilder()
                                                                        .setName("Call")
                                                                        .setInputType(
                                                                                ".proto.request.v1.Request")
                                                                        .setOutputType(
                                                                                ".proto.request.v1.Request")
                                                        )
                                        )
                        )
                        .build()

        val generated = actrContent(generateCode(request))

        assertContains(generated, "com.example.request.v1.RequestOuterClass.Request")
    }

    @Test
    fun generateCodeErrorsOnUnresolvedUnqualifiedRpcType() {
        val specPath = writeDispatchSpec(listOf(
                localRoute("local.LocalService.Call", "local.proto",
                        "local.LocalService", "Call",
                        "MissingRequest", "MissingResponse")
        ))
        val request =
                CodeGeneratorRequest.newBuilder()
                        .addFileToGenerate("local.proto")
                        .setParameter("dispatch_spec=$specPath")
                        .addProtoFile(
                                FileDescriptorProto.newBuilder()
                                        .setName("local.proto")
                                        .setPackage("local")
                                        .addService(
                                                ServiceDescriptorProto.newBuilder()
                                                        .setName("LocalService")
                                                        .addMethod(
                                                                MethodDescriptorProto.newBuilder()
                                                                        .setName("Call")
                                                                        .setInputType("MissingRequest")
                                                                        .setOutputType("MissingResponse")
                                                        )
                                        )
                        )
                        .build()

        val error = assertFailsWith<IllegalArgumentException> { generateCode(request) }

        assertContains(error.message ?: "", "Cannot resolve input type `MissingRequest`")
    }

    @Test
    fun generateCodeWritesMetadataWithDescriptorOwnerRefs() {
        val specPath = writeDispatchSpec(listOf(
                localRoute("local.LocalService.Call", "local.proto",
                        "local.LocalService", "Call",
                        "ask.Request", "ask.Response"),
                remoteRoute("ask.AskService.Ask", "ask.proto",
                        "ask.AskService", "Ask",
                        "ask.Request", "ask.Response",
                        "ask-service", "rpcSignal")
        ))
        val request =
                CodeGeneratorRequest.newBuilder()
                        .addFileToGenerate("ask.proto")
                        .addFileToGenerate("local.proto")
                        .setParameter("dispatch_spec=$specPath")
                        .addProtoFile(
                                FileDescriptorProto.newBuilder()
                                        .setName("ask.proto")
                                        .setPackage("ask")
                                        .addMessageType(
                                                DescriptorProto.newBuilder()
                                                        .setName("Request"))
                                        .addMessageType(
                                                DescriptorProto.newBuilder()
                                                        .setName("Response"))
                                        .addService(
                                                ServiceDescriptorProto.newBuilder()
                                                        .setName("AskService")
                                                        .addMethod(
                                                                MethodDescriptorProto.newBuilder()
                                                                        .setName("Ask")
                                                                        .setInputType(".ask.Request")
                                                                        .setOutputType(".ask.Response")
                                                        )
                                        )
                        )
                        .addProtoFile(
                                FileDescriptorProto.newBuilder()
                                        .setName("local.proto")
                                        .setPackage("local")
                                        .addService(
                                                ServiceDescriptorProto.newBuilder()
                                                        .setName("LocalService")
                                                        .addMethod(
                                                                MethodDescriptorProto.newBuilder()
                                                                        .setName("Call")
                                                                        .setInputType(".ask.Request")
                                                                        .setOutputType(".ask.Response")
                                                        )
                                        )
                        )
                        .build()

        val metadata =
                generateCode(request).fileList.single { it.name == "actr-gen-meta.json" }.content

        assertContains(metadata, "\"schema_version\": \"v1\"")
        assertContains(metadata, "\"plugin_version\": \"0.6.1\"")
        assertContains(metadata, "\"language\": \"kotlin\"")
        assertContains(metadata, "\"local_services\"")
        assertContains(metadata, "\"handler_interface\": \"LocalServiceHandler\"")
        assertContains(metadata, "\"input_ref\"")
        assertContains(metadata, "\"generated_type\"")
        assertContains(metadata, "\"generated_local_routes\"")
        assertContains(metadata, "local.LocalService.Call")
        assertContains(metadata, "\"generated_remote_routes\"")
        assertContains(metadata, "ask.AskService.Ask")
        assertContains(metadata, "\"dependency_alias\": \"ask-service\"")
        assertContains(metadata, "\"client_type\": \"AskServiceClient\"")
        assertContains(metadata, "actr-gen-meta.json")
    }

    @Test
    fun generatedRemoteDispatcherResolvesAliasAtRuntime() {
        val specPath = writeDispatchSpec(listOf(
                remoteRoute("ask.AskService.Ask", "ask.proto",
                        "ask.AskService", "Ask",
                        "ask.Request", "ask.Response",
                        "ask-service")
        ))
        val request =
                CodeGeneratorRequest.newBuilder()
                        .addFileToGenerate("ask.proto")
                        .setParameter("dispatch_spec=$specPath")
                        .addProtoFile(
                                FileDescriptorProto.newBuilder()
                                        .setName("ask.proto")
                                        .setPackage("ask")
                                        .addMessageType(
                                                DescriptorProto.newBuilder().setName("Request"))
                                        .addMessageType(
                                                DescriptorProto.newBuilder().setName("Response"))
                                        .addService(
                                                ServiceDescriptorProto.newBuilder()
                                                        .setName("AskService")
                                                        .addMethod(
                                                                MethodDescriptorProto.newBuilder()
                                                                        .setName("Ask")
                                                                        .setInputType(".ask.Request")
                                                                        .setOutputType(".ask.Response")
                                                        )
                                        )
                        )
                        .build()

        val dispatcher =
                generateCode(request).fileList.single { it.name == "actr_dispatch.kt" }.content

        assertContains(dispatcher, "val actrType = ctx.resolveDependency(\"ask-service\")")
        assertContains(dispatcher, "val target = ctx.discover(actrType)")
        assertContains(dispatcher, "import io.actrium.actr.PayloadType")
        assertContains(dispatcher, "require(timeoutMs > 0) { \"timeoutMs must be > 0, got \$timeoutMs\" }")
        assertContains(dispatcher, "ctx.callRaw(target, routeKey, PayloadType.RPC_RELIABLE, payload, timeoutMs)")
        assertFalse(dispatcher.contains("remoteTargets"))
        assertFalse(dispatcher.contains("ActrType("))
    }

    @Test
    fun generateCodeErrorsOnUnresolvedQualifiedRpcType() {
        val specPath = writeDispatchSpec(listOf(
                localRoute("local.LocalService.Call", "local.proto",
                        "local.LocalService", "Call",
                        "external.MissingRequest", "external.MissingResponse")
        ))
        val request =
                CodeGeneratorRequest.newBuilder()
                        .addFileToGenerate("local.proto")
                        .setParameter("dispatch_spec=$specPath")
                        .addProtoFile(
                                FileDescriptorProto.newBuilder()
                                        .setName("local.proto")
                                        .setPackage("local")
                                        .addService(
                                                ServiceDescriptorProto.newBuilder()
                                                        .setName("LocalService")
                                                        .addMethod(
                                                                MethodDescriptorProto.newBuilder()
                                                                        .setName("Call")
                                                                        .setInputType(
                                                                                ".external.MissingRequest")
                                                                        .setOutputType(
                                                                                ".external.MissingResponse")
                                                        )
                                        )
                        )
                        .build()

        val error = assertFailsWith<IllegalArgumentException> { generateCode(request) }

        assertContains(error.message ?: "", "Cannot resolve input type `external.MissingRequest`")
    }

    @Test
    fun metadataUsesCanonicalMethodNamesAndProtoPaths() {
        val specPath = writeDispatchSpec(listOf(
                remoteRoute("ask.AskService.HTTPServer", "remote/ask.proto",
                        "ask.AskService", "HTTPServer",
                        "ask.Request", "ask.Response",
                        "ask-server")
        ))
        val request =
                CodeGeneratorRequest.newBuilder()
                        .addFileToGenerate(".\\remote\\ask")
                        .setParameter("dispatch_spec=$specPath")
                        .addProtoFile(
                                FileDescriptorProto.newBuilder()
                                        .setName(".\\remote\\ask")
                                        .setPackage("ask")
                                        .addMessageType(
                                                DescriptorProto.newBuilder().setName("Request"))
                                        .addMessageType(
                                                DescriptorProto.newBuilder().setName("Response"))
                                        .addService(
                                                ServiceDescriptorProto.newBuilder()
                                                        .setName("AskService")
                                                        .addMethod(
                                                                MethodDescriptorProto.newBuilder()
                                                                        .setName("HTTPServer")
                                                                        .setInputType(".ask.Request")
                                                                        .setOutputType(".ask.Response")
                                                        )
                                        )
                        )
                        .build()

        val response = generateCode(request)
        val metadata = response.fileList.single { it.name == "actr-gen-meta.json" }.content

        assertContains(metadata, "\"generated_remote_routes\"")
        assertContains(metadata, "ask.AskService.HTTPServer")
        assertContains(metadata, "\"proto_file\": \"remote/ask.proto\"")
        assertContains(actrContent(response), "suspend fun http_server(")
    }
}

private fun actrContent(response: CodeGeneratorResponse): String {
    return response.fileList.single { it.name != "actr-gen-meta.json" && it.name != "actr_dispatch.kt" }.content
}

private fun payloadTypeOption(value: Long): MethodOptions {
    val field =
            UnknownFieldSet.Field.newBuilder()
                    .addVarint(value)
                    .build()
    val unknownFields =
            UnknownFieldSet.newBuilder()
                    .addField(50001, field)
                    .build()
    return MethodOptions.newBuilder().setUnknownFields(unknownFields).build()
}

private fun replyModeOption(value: Long): MethodOptions {
    val field =
            UnknownFieldSet.Field.newBuilder()
                    .addVarint(value)
                    .build()
    val unknownFields =
            UnknownFieldSet.newBuilder()
                    .addField(50002, field)
                    .build()
    return MethodOptions.newBuilder().setUnknownFields(unknownFields).build()
}
