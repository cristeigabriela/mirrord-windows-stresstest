using System.Diagnostics;
using Microsoft.AspNetCore.Mvc;
using StackExchange.Redis;

namespace ShopApi.Controllers;

public sealed record CacheValue(string Value);

/// <summary>The cache: plain get and set, and a burst of parallel round trips.</summary>
[ApiController]
[Route("cache")]
public sealed class CacheController(IConnectionMultiplexer cache) : ControllerBase
{
    private static readonly TimeSpan Ttl = TimeSpan.FromMinutes(10);

    [HttpPut("{key}")]
    public async Task<IActionResult> Set(string key, CacheValue body)
    {
        await cache.GetDatabase().StringSetAsync(key, body.Value, Ttl);
        return Ok(new { key, value = body.Value });
    }

    [HttpGet("{key}")]
    public async Task<IActionResult> Get(string key)
    {
        var value = await cache.GetDatabase().StringGetAsync(key);
        return value.HasValue ? Ok(new { key, value = value.ToString() }) : NotFound(new { key });
    }

    /// <summary>
    /// `n` parallel set-then-get round trips, each on its own key with its own value. Half use the
    /// blocking API from thread-pool threads, half the async one, as mixed code bases do.
    /// </summary>
    [HttpPost("burst")]
    public async Task<IActionResult> Burst([FromQuery] int n = 64, [FromQuery] string tag = "burst")
    {
        var db = cache.GetDatabase();
        var clock = Stopwatch.StartNew();
        var rounds = Enumerable.Range(0, n).Select(i =>
        {
            var key = $"{tag}:{i}";
            var value = $"{tag}:{i}:{Guid.NewGuid():N}";
            return i % 2 == 0
                ? Task.Run(() =>
                {
                    db.StringSet(key, value, Ttl);
                    return db.StringGet(key) == value;
                })
                : RoundTripAsync(db, key, value);
        });
        var results = await Task.WhenAll(rounds);
        var ok = results.Count(matched => matched);
        return Ok(new { n, ok, mismatches = n - ok, ms = clock.ElapsedMilliseconds });
    }

    private static async Task<bool> RoundTripAsync(IDatabase db, string key, string value)
    {
        await db.StringSetAsync(key, value, Ttl);
        return await db.StringGetAsync(key) == value;
    }
}
