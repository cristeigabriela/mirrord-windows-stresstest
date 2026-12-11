using System.Collections.Concurrent;
using Google.Api.Gax;
using Google.Cloud.Firestore;
using Npgsql;
using StackExchange.Redis;

namespace ShopApi;

/// <summary>
/// Registers the three backend clients as singletons, each built on first use.
/// </summary>
/// <remarks>
/// Building on first use means the first request that needs a backend also opens its connection,
/// inside the controller's activation. That's a common shape in real services, and it puts a
/// blocking connect on a thread-pool thread while a request waits.
/// </remarks>
public static class Backends
{
    public static IServiceCollection AddBackends(this IServiceCollection services, IConfiguration config)
    {
        // A blocking Connect with no abortConnect=false: a failed first connect throws right
        // here, while the controller that needs the cache is being created.
        services.AddSingleton<IConnectionMultiplexer>(_ =>
            ConnectionMultiplexer.Connect(Require(config, "ConnectionStrings:Cache")));

        // One data source owns the connection pool; every Open borrows from it.
        services.AddSingleton(_ => NpgsqlDataSource.Create(Require(config, "ConnectionStrings:Db")));
        services.AddSingleton<OrdersSchema>();

        // EmulatorOnly reads FIRESTORE_EMULATOR_HOST and opens a plaintext gRPC (HTTP/2) channel
        // with no credentials. Without that variable it throws, instead of reaching for Google.
        services.AddSingleton(_ => new FirestoreDbBuilder
        {
            ProjectId = Require(config, "Docs:ProjectId"),
            EmulatorDetection = EmulatorDetection.EmulatorOnly,
        }.Build());
        return services;
    }

    private static string Require(IConfiguration config, string key) =>
        config[key] ?? throw new InvalidOperationException($"setting {key} is missing");
}

/// <summary>Creates the orders table once, on the first request that needs it.</summary>
public sealed class OrdersSchema(NpgsqlDataSource db)
{
    private const string CreateTable = """
        create table if not exists orders (
            id bigserial primary key,
            item text not null,
            qty int not null,
            tag text not null default '',
            created_at timestamptz not null default now()
        )
        """;

    private readonly Lazy<Task> _created = new(async () =>
    {
        await using var command = db.CreateCommand(CreateTable);
        await command.ExecuteNonQueryAsync();
    });

    public Task Ensure() => _created.Value;
}

/// <summary>Counts requests that reached the fallback route, by path.</summary>
public sealed class IncomingLog
{
    private readonly ConcurrentDictionary<string, int> _seen = new();

    public void Record(string path) => _seen.AddOrUpdate(path, 1, (_, count) => count + 1);

    public int Count(string path) => _seen.GetValueOrDefault(path);
}
