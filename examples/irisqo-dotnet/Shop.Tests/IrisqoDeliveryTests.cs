using System.Security.Claims;
using Irisqo.AspNetCore;
using Microsoft.AspNetCore.Http;

namespace Shop.Tests;

public sealed class IrisqoDeliveryTests
{
    private static readonly Claim Delivery = new(IrisqoAuthenticationExtensions.DeliveryIdClaim, "42");
    private static readonly Claim Webhook = new(IrisqoAuthenticationExtensions.DeliveryIdClaim, "cb_01jc3k8x2m9q5r7t4v6w8y0z1a");

    // the identity as the scheme makes it: the id of the delivery, a number for a job, cb_ and a ULID for a webhook
    private static DefaultHttpContext Request(string scheme, Claim[] claims, params (string Name, string Value)[] headers)
    {
        var context = new DefaultHttpContext { User = new ClaimsPrincipal(new ClaimsIdentity(claims, scheme)) };
        foreach (var (name, value) in headers)
            context.Request.Headers[name] = value;
        return context;
    }

    [Test]
    public async Task ASignedScheduleRunBindsItsIdAttemptKeyScheduleAndTime()
    {
        var context = Request(IrisqoAuthenticationExtensions.Scheme, [Delivery],
            ("Irisqo-Attempt", "2"), ("Irisqo-Job-Key", "daily-report-01jc3k8x2m"),
            ("Irisqo-Schedule-Id", "daily-report"), ("Irisqo-Scheduled-At", "1800000000"));

        var delivery = await IrisqoDelivery.BindAsync(context);

        await Assert.That(delivery).IsEqualTo(new IrisqoDelivery(42, 2, "daily-report-01jc3k8x2m", "daily-report",
            DateTimeOffset.FromUnixTimeSeconds(1_800_000_000)));
    }

    [Test]
    public async Task AJobWithoutKeyOrScheduleBindsThemAsNull()
    {
        var context = Request(IrisqoAuthenticationExtensions.Scheme, [Delivery], ("Irisqo-Attempt", "0"));

        var delivery = await IrisqoDelivery.BindAsync(context);

        await Assert.That(delivery).IsEqualTo(new IrisqoDelivery(42, 0, null, null, null));
    }

    [Test]
    public async Task ATimePastTheCalendarBindsAsNoTime()
    {
        var context = Request(IrisqoAuthenticationExtensions.Scheme, [Delivery],
            ("Irisqo-Scheduled-At", long.MaxValue.ToString()));

        var delivery = await IrisqoDelivery.BindAsync(context);

        await Assert.That(delivery!.ScheduledFor).IsNull();
    }

    [Test]
    public async Task ARequestOfAnotherSchemeOrAWebhookBindsNothing()
    {
        var bearer = Request("Bearer", [Delivery]);
        var webhook = Request(IrisqoAuthenticationExtensions.Scheme, [Webhook]);

        await Assert.That(await IrisqoDelivery.BindAsync(bearer)).IsNull();
        await Assert.That(await IrisqoDelivery.BindAsync(webhook)).IsNull();
    }
}
