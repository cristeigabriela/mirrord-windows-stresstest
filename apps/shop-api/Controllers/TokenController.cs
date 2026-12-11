using Microsoft.AspNetCore.Mvc;

namespace ShopApi.Controllers;

/// <summary>
/// Reads a credential file whose Linux path comes from the environment, as cloud client libraries
/// do with a mounted service-account token. Under mirrord, the file exists only on the pod.
/// </summary>
/// <remarks>
/// The existence check (a metadata query) and the read (an open) are separate file-system calls,
/// so the answer reports both: one can go remote while the other doesn't.
/// </remarks>
[ApiController]
[Route("token")]
public sealed class TokenController(IConfiguration config) : ControllerBase
{
    [HttpGet]
    public async Task<IActionResult> Get()
    {
        var path = config["TOKEN_FILE"];
        if (string.IsNullOrEmpty(path))
        {
            return NotFound(new { error = "TOKEN_FILE is not set" });
        }
        var exists = System.IO.File.Exists(path);
        try
        {
            var token = await System.IO.File.ReadAllTextAsync(path);
            // Only the length leaves the process, never the token.
            return Ok(new { path, exists, length = token.Length });
        }
        catch (Exception error) when (error is FileNotFoundException or DirectoryNotFoundException)
        {
            return NotFound(new { path, exists, error = $"{error.GetType().Name}: {error.Message}" });
        }
    }
}
