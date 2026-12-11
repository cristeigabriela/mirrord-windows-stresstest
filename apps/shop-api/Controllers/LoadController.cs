using System.Collections.Concurrent;
using System.Diagnostics;
using Google.Cloud.Firestore;
using Microsoft.AspNetCore.Mvc;
using Npgsql;
using StackExchange.Redis;

namespace ShopApi.Controllers;

/// <summary>
/// All three backends at once: `n` cache round trips, `n` database queries and `n` document
/// round trips, all in flight together. Many outgoing connections and streams share the tunnel.
/// </summary>
[ApiController]
[Route("load")]
public sealed class LoadController(IConnectionMultiplexer cache, NpgsqlDataSource db, FirestoreDb docs) : ControllerBase
{
    private const int MaxErrorsShown = 5;

    [HttpGet]
    public async Task<IActionResult> Get([FromQuery] int n = 16, [FromQuery] string tag = "load")
    {
        var errors = new ConcurrentBag<string>();
        var clock = Stopwatch.StartNew();

        async Task<bool> Checked(Func<Task<bool>> call)
        {
            try
            {
                return await call();
            }
            catch (Exception error)
            {
                errors.Add($"{error.GetType().Name}: {error.Message}");
                return false;
            }
        }

        var redis = cache.GetDatabase();
        var cacheCalls = Enumerable.Range(0, n).Select(i => Checked(async () =>
        {
            var key = $"{tag}:cache:{i}";
            await redis.StringSetAsync(key, i, TimeSpan.FromMinutes(10));
            return await redis.StringGetAsync(key) == i;
        }));
        var dbCalls = Enumerable.Range(0, n).Select(i => Checked(async () =>
        {
            await using var command = db.CreateCommand("select $1::int + 1");
            command.Parameters.Add(new NpgsqlParameter<int> { TypedValue = i });
            return (int)(await command.ExecuteScalarAsync())! == i + 1;
        }));
        var docCalls = Enumerable.Range(0, n).Select(i => Checked(async () =>
        {
            var doc = docs.Collection("load").Document($"{tag}-{i}");
            await doc.SetAsync(new Dictionary<string, object> { ["i"] = (long)i });
            var snapshot = await doc.GetSnapshotAsync();
            return snapshot.GetValue<long>("i") == i;
        }));

        var cacheDone = Task.WhenAll(cacheCalls);
        var dbDone = Task.WhenAll(dbCalls);
        var docsDone = Task.WhenAll(docCalls);
        await Task.WhenAll(cacheDone, dbDone, docsDone);

        return Ok(new
        {
            n,
            cache = cacheDone.Result.Count(ok => ok),
            db = dbDone.Result.Count(ok => ok),
            docs = docsDone.Result.Count(ok => ok),
            ms = clock.ElapsedMilliseconds,
            errors = errors.Distinct().Take(MaxErrorsShown),
        });
    }
}
