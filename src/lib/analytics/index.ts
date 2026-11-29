import { invoke } from '@tauri-apps/api/core';
import { isTauriRuntime } from '@/lib/apiAdapter';
import { ConsentManager } from './consent';
import { sanitizers } from './events';
import type {
  AnalyticsEvent,
  EventName,
  AnalyticsSettings
} from './types';

export * from './types';
export * from './events';
export { ConsentManager } from './consent';
export { ResourceMonitor, resourceMonitor } from './resourceMonitor';

/**
 * Local-only diagnostics logger.
 *
 * RatKnight fork: upstream sent these events to PostHog. Here nothing leaves
 * the machine; events are batched and appended by the Rust backend to
 * <app log dir>/diagnostics/events.jsonl (rotated by size). The log can be
 * read to debug problems.
 */
const MAX_QUEUE = 500;

class AnalyticsService {
  private static instance: AnalyticsService;
  private initialized = false;
  private consentManager: ConsentManager;
  private eventQueue: AnalyticsEvent[] = [];
  private flushInterval: ReturnType<typeof setInterval> | null = null;
  private flushing = false;
  private currentScreen: string = 'app_start';

  private constructor() {
    this.consentManager = ConsentManager.getInstance();
  }

  static getInstance(): AnalyticsService {
    if (!AnalyticsService.instance) {
      AnalyticsService.instance = new AnalyticsService();
    }
    return AnalyticsService.instance;
  }

  async initialize(): Promise<void> {
    if (this.initialized) return;
    try {
      await this.consentManager.initialize();
      this.startFlushInterval();
      this.initialized = true;
      this.track('app_started', { app_type: 'desktop' });
    } catch (error) {
      console.error('Failed to initialize diagnostics log:', error);
    }
  }

  async enable(): Promise<void> {
    await this.consentManager.grantConsent();
  }

  async disable(): Promise<void> {
    await this.consentManager.revokeConsent();
    this.eventQueue = [];
  }

  async deleteAllData(): Promise<void> {
    await this.consentManager.deleteAllData();
    this.eventQueue = [];
    if (isTauriRuntime()) {
      try {
        await invoke('clear_diagnostic_events');
      } catch (error) {
        console.error('Failed to clear diagnostics log:', error);
      }
    }
  }

  setScreen(screenName: string): void {
    this.currentScreen = screenName;
    this.track('screen_view', { screen: screenName });
  }

  track(eventName: EventName | string, properties?: Record<string, any>): void {
    if (!this.consentManager.isEnabled()) {
      return;
    }

    const event: AnalyticsEvent = {
      event: eventName,
      properties: {
        ...this.sanitizeProperties(properties || {}),
        screen_name: this.currentScreen,
      },
      timestamp: Date.now(),
      sessionId: this.consentManager.getSessionId(),
      userId: this.consentManager.getUserId(),
    };

    this.eventQueue.push(event);
    if (this.eventQueue.length > MAX_QUEUE) {
      this.eventQueue.splice(0, this.eventQueue.length - MAX_QUEUE);
    }
  }

  identify(_traits?: Record<string, any>): void {
    // No-op: there is no remote profile to identify against.
  }

  private sanitizeProperties(properties: Record<string, any>): Record<string, any> {
    const sanitized: Record<string, any> = {};

    for (const [key, value] of Object.entries(properties)) {
      if (value == null) continue;

      if (key.includes('path') || key.includes('file')) {
        sanitized[key] = typeof value === 'string' ? sanitizers.sanitizeFilePath(value) : value;
      } else if (key.includes('project')) {
        sanitized[key] = typeof value === 'string' ? sanitizers.sanitizeProjectPath(value) : value;
      } else if (key.includes('error') || key.includes('message')) {
        sanitized[key] = typeof value === 'string' ? sanitizers.sanitizeErrorMessage(value) : value;
      } else if (key.includes('agent_name')) {
        sanitized[key] = typeof value === 'string' ? sanitizers.sanitizeAgentName(value) : value;
      } else if (typeof value === 'string') {
        // Strip potential API keys and emails even from the local log, so the
        // file is safe to paste when asking for help.
        let cleanValue = value.replace(/[a-zA-Z0-9]{32,}/g, '***');
        cleanValue = cleanValue.replace(/[\w\.-]+@[\w\.-]+\.\w+/g, '***@***.***');
        sanitized[key] = cleanValue;
      } else {
        sanitized[key] = value;
      }
    }

    return sanitized;
  }

  private async flushEvents(): Promise<void> {
    if (this.flushing || this.eventQueue.length === 0) return;
    if (!isTauriRuntime()) {
      // Web mode has no local log sink; drop events rather than send them anywhere.
      this.eventQueue = [];
      return;
    }

    this.flushing = true;
    const events = this.eventQueue;
    this.eventQueue = [];
    try {
      await invoke('write_diagnostic_events', { events });
    } catch (error) {
      console.error('Failed to write diagnostics log:', error);
    } finally {
      this.flushing = false;
    }
  }

  private startFlushInterval(): void {
    this.flushInterval = setInterval(() => {
      void this.flushEvents();
    }, 5000);
    if (typeof window !== 'undefined') {
      window.addEventListener('beforeunload', () => void this.flushEvents());
    }
  }

  shutdown(): void {
    if (this.flushInterval) {
      clearInterval(this.flushInterval);
      this.flushInterval = null;
    }
    void this.flushEvents();
  }

  isEnabled(): boolean {
    return this.consentManager.isEnabled();
  }

  hasConsented(): boolean {
    return this.consentManager.hasConsented();
  }

  getSettings(): AnalyticsSettings | null {
    return this.consentManager.getSettings();
  }
}

// Export singleton instance
export const analytics = AnalyticsService.getInstance();

// Export for direct usage
export default analytics;

/**
 * Performance tracking utility for better insights
 */
export class PerformanceTracker {
  private static performanceData: Map<string, number[]> = new Map();
  
  /**
   * Record a performance metric
   * Automatically tracks percentiles when enough data is collected
   */
  static recordMetric(operation: string, duration: number): void {
    if (!this.performanceData.has(operation)) {
      this.performanceData.set(operation, []);
    }
    
    const data = this.performanceData.get(operation)!;
    data.push(duration);
    
    // Keep last 100 measurements for memory efficiency
    if (data.length > 100) {
      data.shift();
    }
    
    // Track percentiles every 10 measurements
    if (data.length >= 10 && data.length % 10 === 0) {
      const sorted = [...data].sort((a, b) => a - b);
      const p50 = sorted[Math.floor(sorted.length * 0.5)];
      const p95 = sorted[Math.floor(sorted.length * 0.95)];
      const p99 = sorted[Math.floor(sorted.length * 0.99)];
      
      analytics.track('performance_percentiles', {
        operation,
        p50,
        p95,
        p99,
        sample_size: data.length,
        min: sorted[0],
        max: sorted[sorted.length - 1],
        avg: data.reduce((a, b) => a + b, 0) / data.length,
      });
    }
  }
  
  /**
   * Get current statistics for an operation
   */
  static getStats(operation: string): { p50: number; p95: number; p99: number; count: number } | null {
    const data = this.performanceData.get(operation);
    if (!data || data.length === 0) return null;
    
    const sorted = [...data].sort((a, b) => a - b);
    return {
      p50: sorted[Math.floor(sorted.length * 0.5)],
      p95: sorted[Math.floor(sorted.length * 0.95)],
      p99: sorted[Math.floor(sorted.length * 0.99)],
      count: data.length,
    };
  }
  
  /**
   * Clear data for an operation or all operations
   */
  static clear(operation?: string): void {
    if (operation) {
      this.performanceData.delete(operation);
    } else {
      this.performanceData.clear();
    }
  }
}
